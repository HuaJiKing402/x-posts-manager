/* x-archive 前端：Vue 3（全局构建，模板在运行时编译，没有打包步骤）。
 *
 * 结构：
 * - state        唯一的响应式状态；界面全部由它派生
 * - computed     筛选/排序/统计/作者聚合，依赖变了才重算
 * - PostCard     帖子卡片子组件：props 不变的卡片不会重渲染，
 *               所以轮询更新任务进度时，一千多张卡片里只有相关的几张会动
 * - load/poll    和后端打交道：全量拉一次 /api/state，之后只轮询 /api/progress，
 *               任务结束时用 /api/posts 只刷新那几条
 */
(function () {
  'use strict';
  const { createApp, reactive, computed, onMounted, nextTick } = Vue;

  const ICON_VIDEO = '<svg viewBox="0 0 24 24" fill="currentColor" stroke="none"><path d="M9 7.5v9l7.5-4.5z"/></svg>';
  const ICON_PHOTO = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6"><rect x="3" y="4" width="18" height="14" rx="2"/><path d="M3 14l4.5-4.5 4 4L15 10l6 4"/></svg>';

  const $ = (id) => document.getElementById(id);

  const state = reactive({
    posts: [],
    jobs: {},
    filter: 'all',
    q: '',
    sort: 'date_desc',
    selected: [],
    root: '',
    view: 'posts',
    author: null,
    guideOpen: true,
    guideTouched: false,
    modalId: null,
    modalOpen: false,
    candidates: [],
    curl: '',
    syncing: false,
    syncMsg: '',
    barShow: false,
    barHide: false,
    barLabel: '准备中…',
    barPct: 0,
    toastText: '',
    toastShow: false,
    // 手动截过帧的帖子：本地封面是同名覆盖的，要让浏览器别用旧缓存
    thumbBust: {},
  });

  const snippet = ($('snippet-src') ? $('snippet-src').textContent.trim() : '');

  // ── 纯函数 ───────────────────────────────────────────────────────────
  const mb = (b) => (b / 1048576).toFixed(b > 10485760 ? 0 : 1) + ' MB';
  const knum = (n) => (n >= 1000 ? (n / 1000).toFixed(1) + 'K' : String(n));
  const pad3 = (n) => String(n).padStart(3, '0');
  const LIVE = (j) => j.status === 'queued' || j.status === 'running';

  // 任务状态 → 标签文字/颜色；why 是给用户看的原因（悬停提示、详情里显示）
  function jobLabel(j) {
    if (j.status === 'queued') return { t: '排队', c: 'run' };
    if (j.status === 'running') return { t: '下载中 ' + j.done + '/' + j.total, c: 'run' };
    if (j.status === 'error') return { t: '失败', c: 'err', why: j.error };
    if (j.status === 'partial') return { t: '部分', c: 'part', why: j.error };
    return null;
  }

  // 后端用 x-post-core 的 PostState 算好存档状态，前端不再自己判。
  // BadgeKind → CSS class：Ok=ok / Warn=part / Err=err / Neutral=空
  const BADGE_CLASS = { Ok: 'ok', Warn: 'part', Err: 'err', Neutral: '' };
  const STATE_TEXT = {
    Archived: '已存档', Partial: '部分下载', Pending: '未下载',
    TextOnly: '无媒体', Gone: '媒体已失效',
  };
  function statusOf(p) {
    // 下载中的任务状态是动态的，仍由前端 jobs 覆盖；其余走后端判定
    const j = state.jobs[p.id];
    const label = j ? jobLabel(j) : null;
    if (label) return label;
    if (p.state) {
      const cls = BADGE_CLASS[p.badge] ?? '';
      return { t: STATE_TEXT[p.state] || '', c: cls };
    }
    return { t: '', c: '' };
  }

  function fileUrl(f, id) {
    const bust = id && state.thumbBust[id] ? '?t=' + state.thumbBust[id] : '';
    return '/files/' + encodeURI(f).replace(/#/g, '%23') + bust;
  }

  // 预览图：已下载的图片 > 已存的视频封面 > 后端按需取（/api/thumb）
  const deadThumbs = reactive(new Set());   // 两种取法都失败过的帖子：卡片重挂载时不再反复请求
  function previewSrc(p) {
    if (deadThumbs.has(p.id)) return '';
    const files = p.files || [];
    for (let i = 0; i < p.media.length; i++) {
      if (i < p.dl && files[i] && !files[i].endsWith('.mp4')) return fileUrl(files[i]);
    }
    const t = (p.thumbs || []).find(Boolean);
    if (t) return fileUrl(t, p.id);
    if (p.media.length) return '/api/thumb/' + p.id + '/0';
    return '';
  }

  // ── 后端接口 ─────────────────────────────────────────────────────────
  async function api(path, body) {
    const opt = body === undefined
      ? {}
      : { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) };
    const r = await fetch(path, opt);
    const j = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(j.error || 'HTTP ' + r.status);
    return j;
  }

  let toastTimer = 0;
  function toast(msg) {
    state.toastText = msg;
    state.toastShow = true;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => { state.toastShow = false; }, 3400);
  }

  function showBar(label) {
    state.barHide = false;
    state.barShow = true;
    state.barLabel = label || '准备中…';
    state.barPct = 0;
  }

  // ── 轮询 ─────────────────────────────────────────────────────────────
  let prevLive = {};   // 上一轮还在跑的任务 id
  let lastSig = '';    // 上次任务列表的指纹：没变就不碰 state，界面零重渲染
  let hiding = false;
  let halted = false;   // 用户点了「退出程序」

  async function refreshPosts(ids) {
    const list = await api('/api/posts?ids=' + ids.map(encodeURIComponent).join(','));
    for (const p of list) {
      const i = state.posts.findIndex((x) => x.id === p.id);
      if (i >= 0) state.posts[i] = p;
      // 下载成功后本地就有了图，之前「取不到预览」的标记作废
      if (p.dl > 0) deadThumbs.delete(p.id);
    }
  }

  async function poll() {
    try {
      const r = await api('/api/progress');
      const jobs = r.jobs || [];
      const sig = JSON.stringify(jobs);
      if (sig !== lastSig) {
        lastSig = sig;
        const map = {};
        for (const j of jobs) map[j.post_id] = j;
        state.jobs = map;
      }
      const live = jobs.filter(LIVE);
      // 上一轮还在跑、这一轮已经结束的 → 刷新这几条（done 的任务不会再出现在列表里）
      const finished = Object.keys(prevLive).filter((id) => !live.some((j) => j.post_id === id));
      prevLive = {};
      live.forEach((j) => { prevLive[j.post_id] = true; });

      if (live.length) {
        const done = live.reduce((a, j) => a + j.done, 0);
        const total = live.reduce((a, j) => a + j.total, 0);
        const bytes = live.reduce((a, j) => a + j.bytes, 0);
        if (!state.barHide) state.barShow = true;
        state.barLabel = '下载中 ' + done + '/' + total + ' · ' + mb(bytes);
        state.barPct = total ? Math.min(100, (done / total) * 100) : 0;
      } else if (state.barShow && !hiding) {
        state.barPct = 100;
        hiding = true;
        setTimeout(() => { state.barShow = false; hiding = false; }, 700);
      }
      if (finished.length) await refreshPosts(finished);
    } catch (e) { /* 忽略轮询错误：后端重启时下一轮就恢复了 */ }
    if (!halted) setTimeout(poll, 900);
  }

  async function load(keepScroll) {
    const y = window.scrollY;
    const st = await api('/api/state');
    state.posts = st.posts;
    state.root = st.root;
    const jobs = st.jobs || [];
    lastSig = JSON.stringify(jobs);
    const map = {};
    for (const j of jobs) map[j.post_id] = j;
    state.jobs = map;
    prevLive = {};
    jobs.filter(LIVE).forEach((j) => { prevLive[j.post_id] = true; });
    // 选区里不能再留着已经不在库里的帖子（纯文字帖可以选：下载时会为它生成笔记）
    const byId = new Map(st.posts.map((p) => [p.id, p]));
    state.selected = state.selected.filter((id) => byId.has(id));
    if (st.posts.length && state.guideOpen && !state.guideTouched) state.guideOpen = false;
    if (state.author && !st.posts.some((p) => p.sn === state.author)) state.author = null;
    if (st.warning) toast(st.warning);
    if (keepScroll !== false) nextTick(() => window.scrollTo(0, y));
  }

  // ── 帖子卡片 ─────────────────────────────────────────────────────────
  const PostCard = {
    props: { p: { type: Object, required: true }, i: { type: Number, default: 0 }, job: { type: Object, default: null }, checked: Boolean },
    emits: ['open', 'toggle'],
    setup(props) {
      const st = computed(() => statusOf(props.p));
      const src = computed(() => previewSrc(props.p));
      const hasVideo = computed(() => props.p.media.some((m) => m.kind !== 'photo'));
      const kinds = computed(() => props.p.media.filter((m) => m.kind !== 'photo').length);
      const onImgError = (e) => {
        const el = e.target;
        if (el.dataset.fb) {
          deadThumbs.add(props.p.id);
        } else {
          el.dataset.fb = '1';
          el.src = '/api/thumb/' + props.p.id + '/0?frame=1';
        }
      };
      return { st, src, hasVideo, kinds, onImgError, pad3, knum, mb, ICON_VIDEO, ICON_PHOTO };
    },
    template: '#post-card-tpl',
  };

  // ── 根组件 ───────────────────────────────────────────────────────────
  const App = {
    setup() {
      const list = computed(() => {
        let l = state.posts;
        if (state.author) l = l.filter((p) => p.sn === state.author);
        const q = state.q.trim().toLowerCase();
        if (q) l = l.filter((p) => (p.text + ' ' + p.name + ' ' + p.sn).toLowerCase().includes(q));
        if (state.filter === 'archived') l = l.filter((p) => p.state === 'Archived');
        else if (state.filter === 'pending') l = l.filter((p) => p.state === 'Pending' || p.state === 'Partial');
        else if (state.filter === 'video') l = l.filter((p) => p.media.some((m) => m.kind !== 'photo'));
        else if (state.filter === 'photo') l = l.filter((p) => p.media.some((m) => m.kind === 'photo'));
        const sorters = {
          date_desc: (a, b) => (b.iso || '').localeCompare(a.iso || ''),
          date_asc: (a, b) => (a.iso || '').localeCompare(b.iso || ''),
          fav_desc: (a, b) => b.fav - a.fav,
          size_desc: (a, b) => b.bytes - a.bytes,
        };
        return l.slice().sort(sorters[state.sort] || sorters.date_desc);
      });

      const authors = computed(() => {
        const map = new Map();
        for (const p of state.posts) {
          let a = map.get(p.sn);
          if (!a) { a = { sn: p.sn, name: p.name, count: 0, saved: 0, media: 0, bytes: 0 }; map.set(p.sn, a); }
          a.count += 1;
          if (p.name.length > a.name.length) a.name = p.name;
          if (p.state === 'Archived') a.saved += 1;
          a.media += p.media.length;
          a.bytes += p.bytes;
        }
        let l = [...map.values()];
        const q = state.q.trim().toLowerCase();
        if (q) l = l.filter((a) => (a.name + ' ' + a.sn).toLowerCase().includes(q));
        return l.sort((x, y) => y.count - x.count || x.sn.localeCompare(y.sn));
      });

      const modalPost = computed(() => state.posts.find((p) => p.id === state.modalId) || null);
      const modalMedia = computed(() => {
        const p = modalPost.value;
        if (!p) return [];
        return p.files.map((f, i) => {
          const m = p.media[i];
          if (i >= p.dl) {
            const t = (p.thumbs || [])[i];
            return { type: 'pending', src: t ? fileUrl(t, p.id) : '/api/thumb/' + p.id + '/' + i, label: '媒体 ' + (i + 1) + ' · 尚未下载 · ' + (m.kind === 'photo' ? '图片' : '视频') + ' ' + m.w + '×' + m.h };
          }
          if (f.endsWith('.mp4')) {
            const t = (p.thumbs || [])[i];
            return { type: 'video', src: fileUrl(f), poster: t ? fileUrl(t, p.id) : undefined };
          }
          return { type: 'image', src: fileUrl(f) };
        });
      });

      let searchTimer = 0;
      const onSearch = (v) => {
        // 边打字边重绘一千多张卡片会卡输入：停手 140ms 再筛
        clearTimeout(searchTimer);
        const apply = () => { state.q = v; };
        searchTimer = setTimeout(apply, 140);
      };

      async function download(ids, label) {
        try {
          const r = await api('/api/download', { ids });
          if (!r.queued) return toast('这些帖子不在库里');
          // 小文件可能在下一轮轮询之前就下完了：先把它们记成「在跑」，下一轮发现不在了就会去刷新这几条
          for (const id of ids) prevLive[id] = true;
          showBar('准备中…');
          toast('已加入队列：' + r.queued + ' 条' + (r.skipped ? '（跳过 ' + r.skipped + ' 条不在库里）' : '') + (label ? ' · ' + label : ''));
        } catch (e) { toast('失败：' + e.message); }
      }

      async function openModal(id) {
        const p = state.posts.find((x) => x.id === id);
        if (!p) return;
        state.modalId = id;
        state.modalOpen = true;
      }

      async function modalAction(act) {
        const p = modalPost.value;
        if (!p) return;
        try {
          if (act === 'dl') download([p.id]);
          if (act === 'open') await api('/api/reveal', { ids: [p.id] });
          if (act === 'url') window.open('https://x.com/' + p.sn + '/status/' + p.id, '_blank');
          if (act === 'frame') {
            const idx = p.media.map((m, i) => (m.kind !== 'photo' ? i : -1)).filter((i) => i >= 0);
            toast('正在从视频截帧…');
            let bad = 0;
            for (const i of idx) {
              const r = await fetch('/api/thumb/' + p.id + '/' + i + '?force=1&frame=1');
              if (!r.ok) bad += 1;
            }
            await refreshPosts([p.id]);
            state.thumbBust = Object.assign({}, state.thumbBust, { [p.id]: Date.now() });
            toast(bad ? (idx.length - bad) + ' 张已更新，' + bad + ' 张失败（可能需要 ffmpeg 或视频已失效）' : '预览图已更新');
          }
          if (act === 'del') {
            if (!confirm('删除这条帖子的本地文件（md + 媒体）？原帖不受影响。')) return;
            await api('/api/delete', { ids: [p.id] });
            state.modalOpen = false;
            toast('已删除本地文件');
            await refreshPosts([p.id]);
          }
          if (act === 'forget') {
            if (!confirm('从库里移除这条记录？本地文件不会自动删除。')) return;
            await api('/api/forget', { ids: [p.id] });
            state.modalOpen = false;
            state.selected = state.selected.filter((id) => id !== p.id);
            toast('已移除');
            await load(false);
          }
        } catch (e) { toast('失败：' + e.message); }
      }

      async function doImport(payload, label) {
        try {
          const r = await api('/api/import', payload);
          toast(label + '：解析 ' + r.parsed + ' 条，新增 ' + r.added + ' 条');
          await load();
          await refreshCandidates();
        } catch (e) { toast('导入失败：' + e.message); }
      }

      async function refreshCandidates() {
        try { state.candidates = await api('/api/candidates'); } catch (e) { /* 后端没起来时忽略 */ }
      }

      async function pollSync() {
        let s;
        try { s = await api('/api/sync-status'); } catch (e) { setTimeout(pollSync, 1200); return; }
        if (s.error) { state.syncMsg = '失败：' + s.error; state.syncing = false; return; }
        state.syncMsg = s.msg || '';
        if (s.running) { setTimeout(pollSync, 800); return; }
        state.syncing = false;
        if (s.done) {
          state.curl = '';
          await load();
          await refreshCandidates();
          setTimeout(() => { state.syncMsg = ''; }, 6000);
        }
      }

      const pickFile = () => $('fileInput').click();
      const onFile = (e) => {
        const f = e.target.files && e.target.files[0];
        if (f) readFile(f);
        e.target.value = '';
      };
      const readFile = (file) => {
        const r = new FileReader();
        r.onload = () => doImport({ text: String(r.result) }, file.name);
        r.readAsText(file);
      };
      const importPath = (path, name) => doImport({ path }, name);

      const filters = [
        { k: 'all', t: '全部' }, { k: 'archived', t: '已存档' }, { k: 'pending', t: '未下载' },
        { k: 'video', t: '有视频' }, { k: 'photo', t: '有图片' },
      ];

      onMounted(async () => {
        document.addEventListener('keydown', (e) => { if (e.key === 'Escape') state.modalOpen = false; });
        document.addEventListener('dragover', (e) => e.preventDefault());
        document.addEventListener('drop', (e) => {
          e.preventDefault();
          const f = e.dataTransfer.files && e.dataTransfer.files[0];
          if (f) readFile(f);
        });
        // 在页面任意位置粘贴 cURL：自动展开指引并填进输入框
        document.addEventListener('paste', (e) => {
          const t = e.target;
          if (t && (t.tagName === 'TEXTAREA' || t.tagName === 'INPUT')) return;
          const text = e.clipboardData ? e.clipboardData.getData('text') : '';
          if (!text || !text.includes('auth_token=')) return;
          e.preventDefault();
          state.curl = text.trim();
          state.guideTouched = true;
          state.guideOpen = true;
          nextTick(() => {
            const box = $('curlBox');
            if (box) { box.scrollIntoView({ behavior: 'smooth', block: 'center' }); box.focus(); }
          });
          toast('已识别 cURL，点「开始抓取」');
        });

        await load(false);
        // 深链：?guide=1 / ?view=authors / ?author=<sn> / ?open=<id>
        const qp = new URLSearchParams(location.search);
        if (qp.get('guide') === '1') { state.guideOpen = true; state.guideTouched = true; }
        if (qp.get('view') === 'authors') state.view = 'authors';
        if (qp.get('author')) { state.author = qp.get('author'); state.view = 'posts'; }
        if (qp.get('open')) openModal(qp.get('open'));
        refreshCandidates();
        setTimeout(poll, 400);
      });

      const total = computed(() => state.posts.length);
      const archived = computed(() => state.posts.reduce((n, p) => n + (p.state === 'Archived' ? 1 : 0), 0));
      const size = computed(() => state.posts.reduce((a, p) => a + p.bytes, 0));
      const toggleSel = (id, on) => {
        const i = state.selected.indexOf(id);
        if (on && i < 0) state.selected.push(id);
        if (!on && i >= 0) state.selected.splice(i, 1);
      };

      return {
        state, snippet, list, authors, modalPost, modalMedia, filters, reveal,
        total,
        archived,
        archivedPct: computed(() => (state.posts.length ? (archived.value / state.posts.length * 100).toFixed(1) + '%' : '0')),
        mediaCount: computed(() => state.posts.reduce((a, p) => a + p.media.length, 0)),
        size,
        sizeMb: computed(() => Math.round(size.value / 1048576)),
        authorName: computed(() => { const p = state.posts.find((x) => x.sn === state.author); return p ? p.name : ''; }),
        modalStatus: computed(() => (modalPost.value ? statusOf(modalPost.value) : { t: '', c: '' })),
        tabHint: computed(() => (state.view === 'authors' ? authors.value.length + ' 位作者 · 库内 ' + state.posts.length + ' 条' : '')),
        // 方法
        mb, knum, pad3,
        onSearch,
        setView(v) { state.view = v; window.scrollTo({ top: 0, behavior: 'smooth' }); },
        toggleGuide() {
          state.guideTouched = true;
          state.guideOpen = !state.guideOpen;
          if (state.guideOpen) nextTick(() => $('guide').scrollIntoView({ behavior: 'smooth', block: 'start' }));
        },
        toggleSel,
        selectAll() {
          const all = list.value.length && list.value.every((p) => state.selected.includes(p.id));
          if (all) {
            const shown = new Set(list.value.map((p) => p.id));
            state.selected = state.selected.filter((id) => !shown.has(id));
          } else {
            list.value.forEach((p) => toggleSel(p.id, true));
          }
        },
        downloadSelected() { download(state.selected.slice()); },
        downloadAuthor(sn) {
          const ids = state.posts.filter((p) => p.sn === sn && (p.state === 'Pending' || p.state === 'Partial')).map((p) => p.id);
          if (!ids.length) return toast('该作者没有待下载的媒体');
          download(ids, '@' + sn);
        },
        viewAuthor(sn) { state.author = sn; state.view = 'posts'; window.scrollTo({ top: 0, behavior: 'smooth' }); },
        revealAuthor(sn) {
          const p = state.posts.find((x) => x.sn === sn);
          if (p) reveal([p.id]);
        },
        async deleteSelected() {
          const ids = state.selected.slice();
          if (!ids.length) return;
          if (!confirm('删除 ' + ids.length + ' 条帖子的本地文件（md + 媒体）？')) return;
          try {
            await api('/api/delete', { ids });
            state.selected = [];
            toast('已删除');
            await load();
          } catch (e) { toast('失败：' + e.message); }
        },
        async stopAll() {
          try {
            const r = await api('/api/cancel', {});
            toast(r.cancelled ? '已停止 ' + r.cancelled + ' 条，没下完的文件下次接着下' : '当前没有进行中的下载');
          } catch (e) { toast('停止失败：' + e.message); }
        },
        async quit() {
          if (!confirm('退出后台程序？正在下载的任务会停下（已下完的文件不受影响，没下完的下次续传）。')) return;
          try { await api('/api/quit', {}); } catch (e) { /* 服务已退出，连接被断开属正常 */ }
          halted = true;   // 后端没了，轮询不必再继续
          const app = $('app');
          app.innerHTML = '<div style="min-height:100vh;display:grid;place-items:center;padding:40px;text-align:center;line-height:2">' +
            '<div><b style="font-size:20px">已退出</b><br><span style="color:var(--label2)">后台程序已结束，这个标签页可以关掉了。</span></div></div>';
        },
        async changeRoot() {
          const path = prompt('新的存档目录（绝对路径）：', state.root);
          if (!path) return;
          try {
            const r = await api('/api/root', { path });
            state.selected = [];
            toast('已切换：' + r.root + (r.warning ? '（' + r.warning + '）' : ''));
            await load();
          } catch (e) { toast('失败：' + e.message); }
        },
        openModal, modalAction,
        pickFile, onFile, importPath, refreshCandidates,
        async startSync() {
          const text = state.curl.trim();
          if (!text) return toast('先粘贴 Copy as cURL 的内容');
          state.syncMsg = '连接接口…';
          state.syncing = true;
          try { await api('/api/sync', { text }); pollSync(); } catch (e) { state.syncMsg = '失败：' + e.message; state.syncing = false; }
        },
        async copySnippet() {
          try { await navigator.clipboard.writeText(snippet); toast('脚本已复制，去 Console 粘贴'); } catch (e) { toast('复制失败，请手动选中代码复制'); }
        },
        initial(a) { return (a.name || a.sn).trim().charAt(0).toUpperCase(); },
        pending(a) { return a.count - a.saved; },
      };
    },
    template: '#app-tpl',
  };

  async function reveal(ids) {
    try { await api('/api/reveal', { ids }); } catch (e) { toast(e.message); }
  }

  createApp(App).component('post-card', PostCard).mount('#app');
})();
