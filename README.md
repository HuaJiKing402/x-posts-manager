# X 点赞存档（x-archive）

一个纯本地的桌面小工具：把 X（Twitter）里点过赞的帖子抓成 JSON，导入后逐条预览图片 / 视频，并一键按最高画质下载到本地，同时生成 Obsidian 能直接打开的 Markdown 笔记。

Rust 编写，单文件可执行，内嵌前端页面，不需要 Node、Python 或数据库。

## 它解决什么

X 没有公开的「点赞列表」接口，`/i/api/1.1/favorites/list.json` 也已经下线。唯一可行的方式是借用你自己浏览器里已登录的页面，调一次 GraphQL 的 `Likes` 接口。这个工具把三件麻烦事串了起来：

1. 给你现成的控制台脚本（点一下复制），自动抓取全部分页并导出 `x_likes_full.json`
2. 导入 JSON 后立即出缩略图墙，可按已下载 / 未下载 / 有视频 / 有图片筛选，也能全文搜索
3. 「作者」视图按发帖人聚合（条数、已存档、媒体项、占用体积），可一键下载某位作者的全部未存档内容，或跳到该作者的帖子列表
4. 批量下载最高画质媒体（图片取 `?name=orig` 原图，视频取 `video_info` 里码率最高的 MP4，含 4K 档），并写出 Markdown
5. 视频会额外存一张官方封面图（`_thumb.jpg`），列表卡片和播放器都用它做预览，不会出现黑块
6. 没下载过的帖子也有预览图：界面请求 `/api/thumb/<id>/<n>`，后端按「本地缓存 → X 官方缩略图 → 视频截帧」的顺序现取并缓存，所以能一边浏览一边补图，不必先下整条媒体
7. 视频截帧用 ffmpeg：已下载的直接解码本地文件；没下载的走 HTTP Range 只读一小段（实测一次约 2.5 秒、几十 KB），不会为了预览把整条视频拉下来

## 界面

视觉沿用《明日方舟》莱茵生命的实验室风格：纸白底 + 发丝线 + 等宽编号 + 酸绿点缀，左侧竖排标识栏，顶部四格指标（条目 / 已存档 / 媒体 / 占用），卡片带 `№` 索引与 `PCS // VID` 角标，按钮直角、主操作为墨黑实底。

## 使用

1. 双击 `x-archive.exe`，浏览器会自动打开界面（`127.0.0.1` 随机端口，仅本机可访问）
2. 点「抓取指引」，用**推荐方式**：Chrome 打开 `x.com/i/history/likes` → F12 → Network → 筛 `Likes` → 刷新 → 右键那条 `graphql/.../Likes` 请求 → Copy → Copy as cURL → 粘进应用 → 开始抓取
3. 应用自己翻完所有分页并入库（这段 cURL 里同时带着 `auth_token`、`ct0`、queryId 和 features，不需要在页面里跑脚本）
4. 勾选帖子 → 「下载所选」，或用筛选器批量处理；完成后打开目录即可看到 `用户名/status/推文ID.md` 与同名媒体

> `auth_token` 是 HttpOnly，任何 JS 都读不到，所以「只抓令牌」不能靠 `document.cookie`；Copy as cURL 是拿到它最省事的途径。备用方案是控制台脚本（在页面里翻页并导出 JSON），仍然保留。

作者视图里每张卡片有「下载未存档」「查看帖子」「目录」三个入口；「查看帖子」会把帖子列表过滤到该作者，顶部出现可清除的作者筛选条。

也支持深链直接打开：`/?view=authors` 进作者视图，`/?author=<screen_name>` 过滤某位作者，`/?open=<推文ID>` 打开详情。

## 磁盘结构

```
<存档目录>/
  index.md                     全部帖子的双链索引
  _data/posts.json             库索引（删掉会重新导入）
  _data/thumbs/                预览图缓存（可随时删，删了会按需重下；`.miss` 为取不到的标记）
  _data/import-*.json          每次导入的原始 JSON 备份
  <用户名>/status/
    <推文ID>.md                带 frontmatter 的笔记，媒体以相对路径嵌入
    <推文ID>_01.jpg|mp4
    <推文ID>_01_thumb.jpg      视频封面（仅视频有）
```

`xpm-config.json` 记录存档目录，放在 exe 旁边；也可以设环境变量 `XPM_ROOT` 覆盖，或在界面右上角「更改」。

## 说明

- 只监听 `127.0.0.1`，数据不出本机；不解析媒体内容，只按原始文件保存
- 已存在的文件会跳过，中断后重复点下载即可续传（按文件粒度）
- 视频在应用内用浏览器原生 `<video>` 播放，双击文件也能用系统播放器；播放器用封面图做 poster，点开就能看到画面
- 封面图/预览图只是 X 接口自带的缩略图（`media_url_https`），不解析视频内容
- 预览图在滚动到可见时才取（`loading="lazy"`），并发上限 6；取不到的记 `.miss`，12 小时内不重试，避免反复打无效请求
- 截帧需要 `ffmpeg`（可选）：放在 exe 同目录，或 `ffmpeg.exe` 在系统 PATH 里，或用环境变量 `XPM_FFMPEG` 指定。没有 ffmpeg 时只是少了「视频截帧」这一路兜底，其余功能不受影响
- 详情弹窗里「用视频截帧」可以强制丢掉当前封面，重新从视频里取一帧（`/api/thumb/<id>/<n>?force=1&frame=1`）
- 调 ffmpeg 时用 `CREATE_NO_WINDOW` 起子进程，不会闪控制台黑框；探测 ffmpeg、打开浏览器也一样处理
- 需要联网访问 `pbs.twimg.com` / `video.twimg.com`；有系统代理时会自动沿用

## 从源码构建

```bash
cargo build --release
# 产物：target/release/x-posts-manager.exe
```

依赖：axum（HTTP）、reqwest（下载）、serde（JSON）、tokio（异步）、tower-http（静态文件，支持 Range 请求，视频可拖动进度）。
