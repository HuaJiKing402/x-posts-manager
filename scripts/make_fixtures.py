"""生成端到端测试用的夹具：4 条帖子的点赞 JSON + 一个假媒体服务器目录。

用法：python scripts/make_fixtures.py <夹具目录> [假服务器端口，默认 18765]
然后：python -m http.server <端口> --bind 127.0.0.1 --directory <夹具目录>/mock
再启动程序：XPM_ROOT=<夹具目录>/root1 XPM_NOOPEN=1 ./target/debug/x-posts-manager.exe --no-open

夹具里的 4 条帖子分别覆盖：正常多图 + 视频、链接已失效（404）、纯文字、40MB 大文件。
"""
import json, os, struct, sys, zlib

E = os.path.normpath(sys.argv[1] if len(sys.argv) > 1 else "xpm-e2e")
PORT = int(sys.argv[2]) if len(sys.argv) > 2 else 18765
MOCK = os.path.join(E, "mock")
os.makedirs(MOCK, exist_ok=True)
for r in ("root1", "root2"):
    os.makedirs(os.path.join(E, r), exist_ok=True)


def png(w, h, color):
    """最小合法 PNG（真彩 RGB）"""
    raw = b"".join(b"\x00" + bytes(color) * w for _ in range(h))

    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)

    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")


files = {"a.png": png(64, 40, (200, 30, 40)), "b.png": png(80, 50, (30, 120, 220)), "cover.png": png(64, 36, (240, 200, 20)), "v.mp4": os.urandom(300000), "big.bin": os.urandom(40 * 1024 * 1024)}
for name, data in files.items():
    with open(os.path.join(MOCK, name), "wb") as f:
        f.write(data)

base = f"http://127.0.0.1:{PORT}"


def post(pid, sn, name, text, media):
    return {"rest_id": pid, "legacy": {"full_text": text, "created_at": "Mon Nov 02 17:01:26 +0000 2026", "favorite_count": 12, "retweet_count": 3, "reply_count": 1, "extended_entities": {"media": media}}, "core": {"user_results": {"result": {"core": {"screen_name": sn, "name": name}}}}, "views": {"count": "345"}}


def photo(url, w, h):
    return {"type": "photo", "media_url_https": url, "original_info": {"width": w, "height": h}}


def video(url, cover, w, h):
    return {"type": "video", "media_url_https": cover, "original_info": {"width": w, "height": h}, "video_info": {"variants": [{"content_type": "video/mp4", "url": url, "bitrate": 2176000}]}}


posts = [
    post("2111000000000000001", "alice", "Alice A", "first post with two **photos** & <tags>\nsecond line https://t.co/x [[wiki|link]]", [photo(f"{base}/a.png", 64, 40), photo(f"{base}/b.png", 80, 50), video(f"{base}/v.mp4", f"{base}/cover.png", 1280, 720)]),
    post("2111000000000000002", "bob", "Bob B", "dead link here", [photo(f"{base}/gone.png", 10, 10)]),
    post("2111000000000000003", "carol", "Carol C", "no media post", []),
    post("2111000000000000004", "dave", "Dave D", "big file", [video(f"{base}/big.bin", f"{base}/cover.png", 1, 1)]),
]
with open(os.path.join(E, "likes.json"), "w", encoding="utf-8") as f:
    json.dump(posts, f)
print("夹具已生成：", E)
print("下一步：python -m http.server %d --bind 127.0.0.1 --directory \"%s\"" % (PORT, MOCK))
