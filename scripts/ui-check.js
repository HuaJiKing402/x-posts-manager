// 界面端到端验证：加载页面、收集 console 报错、截图、走一遍「弹窗里下载 → 轮询 → 局部刷新」。
// 用法：node scripts/ui-check.js <界面地址> <截图目录> <Chrome 路径> <puppeteer-core 所在目录> <夹具目录>
// 前提同 e2e.py；会删除并重新下载夹具里的一条帖子，不要对着真实存档目录跑。
const path = require('path');
const fs = require('fs');
const puppeteer = require(path.join(process.argv[5], 'puppeteer-core'));
const BASE = process.argv[2];
const OUT = process.argv[3];
const CHROME = process.argv[4];
const E = process.argv[6];
const ID = { p1: '2111000000000000001', p2: '2111000000000000002', p3: '2111000000000000003', p4: '2111000000000000004' };
const problems = [];
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function api(method, p, body) {
  const r = await fetch(BASE + p, { method, headers: { 'content-type': 'application/json', origin: BASE }, body: body ? JSON.stringify(body) : undefined });
  return r.json();
}

(async () => {
  if (!fs.existsSync(CHROME)) throw new Error('找不到 Chrome：' + CHROME);
  fs.mkdirSync(OUT, { recursive: true });

  await api('POST', '/api/import', { path: path.join(E, 'likes.json') });
  await api('POST', '/api/delete', { ids: Object.values(ID) });
  await api('POST', '/api/download', { ids: Object.values(ID) });
  for (let i = 0; i < 200; i++) { const p = await api('GET', '/api/progress'); if (!p.busy) break; await sleep(100); }
  // p1 先删掉，留着在页面里走一遍真实下载
  await api('POST', '/api/delete', { ids: [ID.p1] });

  const browser = await puppeteer.launch({ executablePath: CHROME, headless: true, args: ['--blink-settings=preferredColorScheme=1'] });
  const page = await browser.newPage();
  page.on('pageerror', (e) => problems.push('pageerror: ' + e.message));
  page.on('requestfailed', (r) => problems.push('requestfailed: ' + r.url() + ' ' + (r.failure() || {}).errorText));
  // p2 的链接本来就不存在，它的预览图 404 是预期内的，不算问题
  page.on('response', (r) => { if (r.status() >= 400 && !/\/api\/thumb\//.test(r.url())) problems.push(`http ${r.status()} ${r.url()}`); });
  page.on('console', (m) => { if (m.type() === 'error' && !/Failed to load resource/.test(m.text())) problems.push('console.error: ' + m.text()); });

  await page.setViewport({ width: 1440, height: 900, deviceScaleFactor: 1 });
  await page.goto(BASE + '/', { waitUntil: 'networkidle2' });
  await page.waitForSelector('article.post', { timeout: 10000 });
  await sleep(600);
  const report = {}; report.appHtml = '';
  report.cards = await page.$$eval('article.post', (a) => a.length);
  report.metrics = await page.$$eval('.metric', (m) => m.map((x) => x.textContent.replace(/\s+/g, ' ').trim()));
  report.tags = await page.$$eval('article.post .tag', (t) => t.map((x) => x.textContent.trim()));
  report.templateLeftovers = (await page.$eval('#app', (x) => x.innerHTML)).match(/\{\{[^}]*\}\}/g) || [];
await page.screenshot({ path: path.join(OUT, '1-light-home.png') });
await page.screenshot({ path: path.join(OUT, '2-light-posts-full.png'), fullPage: true });

  // 详情弹窗
  await page.click(`article.post[data-id="${ID.p4}"] .thumb`);
  await page.waitForSelector('#modal.show', { timeout: 5000 });
  await sleep(800);
  report.modalStats = await page.$eval('#mStats', (x) => x.textContent.replace(/\s+/g, ' ').trim());
  report.modalVideo = await page.$$eval('#mMedia video', (v) => v.map((x) => ({ src: x.getAttribute('src'), poster: !!x.getAttribute('poster'), ready: x.readyState, w: x.videoWidth })));
await page.screenshot({ path: path.join(OUT, '3-light-modal.png') });
  await page.click('#mClose');
  await sleep(300);

  // 作者页
  await page.evaluate(() => [...document.querySelectorAll('button.tab')].find((b) => b.textContent.trim() === '作者').click());
  await page.waitForSelector('#viewAuthors .author', { timeout: 5000 });
  await sleep(400);
  report.authors = await page.$$eval('#viewAuthors .author', (a) => a.length);
await page.screenshot({ path: path.join(OUT, '4-light-authors.png') });
  await page.evaluate(() => [...document.querySelectorAll('button.tab')].find((b) => b.textContent.trim() === '帖子').click());
  await sleep(300);

  // 深色
  await page.emulateMediaFeatures([{ name: 'prefers-color-scheme', value: 'dark' }]);
  await sleep(400);
await page.screenshot({ path: path.join(OUT, '5-dark-home.png') });
  await page.click(`article.post[data-id="${ID.p1}"] .thumb`);
  await page.waitForSelector('#modal.show', { timeout: 5000 });
  await sleep(600);
  report.p1WhyBefore = await page.$eval('#mStats', (x) => x.textContent.replace(/\s+/g, ' ').trim());
await page.screenshot({ path: path.join(OUT, '6-dark-modal-pending.png') });
  // 在弹窗里点「下载最高画质」，走真实下载 + 轮询 + 局部刷新
  await page.evaluate(() => [...document.querySelectorAll('#mActions button')].find((b) => b.textContent.trim() === '下载最高画质').click());
  await sleep(250);
  report.barShownDuringDownload = await page.$eval('#bar', (x) => x.classList.contains('show'));
await page.screenshot({ path: path.join(OUT, '7-dark-downloading.png') });
  for (let i = 0; i < 150; i++) { const p = await api('GET', '/api/progress'); if (!p.busy) break; await sleep(100); }
  await sleep(1500);
  report.p1AfterDownload = await page.$eval('#mStats', (x) => x.textContent.replace(/\s+/g, ' ').trim());
  report.p1CardTagAfter = await page.$eval(`article.post[data-id="${ID.p1}"] .tag`, (x) => x.textContent.trim());
  report.p1ThumbLoaded = await page.$eval(`article.post[data-id="${ID.p1}"] .thumb img`, (x) => x.complete && x.naturalWidth > 0);
  report.barHiddenAfter = !(await page.$eval('#bar', (x) => x.classList.contains('show')));
await page.screenshot({ path: path.join(OUT, '8-dark-modal-done.png') });
  await page.click('#mClose');

  // 搜索防抖
  await page.type('.search input', 'dave');
  await sleep(500);
  report.searchCards = await page.$$eval('article.post', (a) => a.length);
  await page.evaluate(() => { const i = document.querySelector('.search input'); i.value = ''; i.dispatchEvent(new Event('input', { bubbles: true })); });
  await sleep(500);

  // 移动端
  await page.emulateMediaFeatures([{ name: 'prefers-color-scheme', value: 'light' }]);
  await page.setViewport({ width: 390, height: 844, deviceScaleFactor: 2, isMobile: true, hasTouch: true });
  await sleep(500);
await page.screenshot({ path: path.join(OUT, '9-mobile-home.png') });
  report.mobileHorizOverflow = await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth + 1);

  await browser.close();
  console.log(JSON.stringify(report, null, 1));
  console.log('PROBLEMS:', problems.length ? problems : 'none');
})().catch((e) => { console.error('SCRIPT ERROR', e); process.exit(1); });
