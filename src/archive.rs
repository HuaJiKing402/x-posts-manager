//! XARC v1：自定义顺序归档格式（元文件 + md + 媒体），可选密码加密。
//!
//! 设计见 `x-archive-native/EXPORT.md`。要点：
//! - 文件头 80B 明文，之后所有内容（含尾标记）可整体加密；
//! - 没有中央目录，边写边传，Android 的 SAF 输出流（不可 seek）也能直接用；
//! - 每 64KB 一块 XChaCha20-Poly1305，文件头作为 AAD；
//! - 明文包用 CRC32 查损坏，加密包用 AEAD 同时查篡改。

use std::io::{self, Read, Write};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Nonce, Payload};
use chacha20poly1305::XChaCha20Poly1305;
use crc32fast::Hasher;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroize;

use crate::model::Post;

pub const MAGIC: [u8; 4] = *b"XARC";
pub const HEADER_LEN: usize = 80;
pub const TRAILER_MAGIC: u32 = 0x5841_4345; // "XACE"
/// 每块明文上限。密文块 = 明文 + 16B tag，必须能塞进 u16 长度前缀：
/// 65535 - 16 = 65519，比 64 KiB 少 1 字节。
pub const CHUNK: usize = 64 * 1024 - 17;
pub const KEY_CHECK_DOMAIN: &[u8] = b"xarc-check";

pub const KIND_META: u8 = 1;
pub const KIND_MD: u8 = 2;
pub const KIND_MEDIA: u8 = 3;
pub const KIND_THUMB: u8 = 4;
pub const KIND_INDEX: u8 = 5;

pub const METHOD_STORE: u8 = 0;
pub const METHOD_DEFLATE: u8 = 1;

const FLAG_ENCRYPTED: u32 = 1;
const KDF_ID_ARGON2ID: u8 = 1;
const KDF_MEM_KIB: u32 = 32 * 1024;
const KDF_TIME: u32 = 3;
const KDF_PARALLEL: u32 = 2;
const KEY_LEN: usize = 32;

fn ioe(msg: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

// ——— 文件头 / 元数据 —————————————————————————————————————

#[derive(Clone, Debug)]
pub struct Header {
    pub version: u16,
    pub flags: u32,
    pub kdf_id: u8,
    pub kdf_mem_kib: u32,
    pub kdf_time: u32,
    pub kdf_parallel: u8,
    pub salt: [u8; 16],
    pub base_nonce: [u8; 16],
    pub key_check: [u8; 8],
    pub volume_index: u16,
    pub volume_total: u16,
}

impl Header {
    pub fn new(encrypted: bool) -> Self {
        let mut h = Self {
            version: 1,
            flags: if encrypted { FLAG_ENCRYPTED } else { 0 },
            kdf_id: if encrypted { KDF_ID_ARGON2ID } else { 0 },
            kdf_mem_kib: if encrypted { KDF_MEM_KIB } else { 0 },
            kdf_time: if encrypted { KDF_TIME } else { 0 },
            kdf_parallel: if encrypted { KDF_PARALLEL as u8 } else { 0 },
            salt: [0u8; 16],
            base_nonce: [0u8; 16],
            key_check: [0u8; 8],
            volume_index: 0,
            volume_total: 1,
        };
        if encrypted {
            let mut rng = rand::rng();
            rng.fill_bytes(&mut h.salt);
            rng.fill_bytes(&mut h.base_nonce);
        }
        h
    }

    pub fn encrypted(&self) -> bool {
        self.flags & FLAG_ENCRYPTED != 0
    }

    fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..4].copy_from_slice(&MAGIC);
        b[4..6].copy_from_slice(&self.version.to_le_bytes());
        b[6..8].copy_from_slice(&(HEADER_LEN as u16).to_le_bytes());
        b[8..12].copy_from_slice(&self.flags.to_le_bytes());
        b[12] = self.kdf_id;
        b[13..17].copy_from_slice(&self.kdf_mem_kib.to_le_bytes());
        b[17..21].copy_from_slice(&self.kdf_time.to_le_bytes());
        b[21] = self.kdf_parallel;
        b[22..38].copy_from_slice(&self.salt);
        b[38..54].copy_from_slice(&self.base_nonce);
        b[54..62].copy_from_slice(&self.key_check);
        b[62..64].copy_from_slice(&self.volume_index.to_le_bytes());
        b[64..66].copy_from_slice(&self.volume_total.to_le_bytes());
        b
    }

    fn from_bytes(b: &[u8; HEADER_LEN]) -> io::Result<Self> {
        if b[0..4] != MAGIC {
            return Err(ioe("不是 XARC 归档（magic 不匹配）"));
        }
        let version = u16::from_le_bytes([b[4], b[5]]);
        if version != 1 {
            return Err(ioe(format!("不支持的 XARC 版本：{version}")));
        }
        let size = u16::from_le_bytes([b[6], b[7]]) as usize;
        if size != HEADER_LEN {
            return Err(ioe(format!("文件头长度异常：{size}")));
        }
        let mut h = Self {
            version,
            flags: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            kdf_id: b[12],
            kdf_mem_kib: u32::from_le_bytes([b[13], b[14], b[15], b[16]]),
            kdf_time: u32::from_le_bytes([b[17], b[18], b[19], b[20]]),
            kdf_parallel: b[21],
            salt: [0u8; 16],
            base_nonce: [0u8; 16],
            key_check: [0u8; 8],
            volume_index: u16::from_le_bytes([b[62], b[63]]),
            volume_total: u16::from_le_bytes([b[64], b[65]]),
        };
        h.salt.copy_from_slice(&b[22..38]);
        h.base_nonce.copy_from_slice(&b[38..54]);
        h.key_check.copy_from_slice(&b[54..62]);
        if h.encrypted() && h.kdf_id != KDF_ID_ARGON2ID {
            return Err(ioe(format!("不支持的 KDF：{}", h.kdf_id)));
        }
        Ok(h)
    }
}

/// 独立 JSON 与归档 meta 共用的结构。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Meta {
    #[serde(default = "default_schema")]
    pub schema: String,
    pub version: u32,
    pub exported_at: String,
    pub app_version: String,
    pub post_count: usize,
    pub posts: Vec<Post>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_media: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_count: Option<usize>,
}

fn default_schema() -> String {
    "x-likes-meta".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EntryIndex {
    pub path: String,
    pub kind: u8,
    pub size: u64,
    pub crc32: u32,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub kind: u8,
    pub method: u8,
    pub name: String,
    pub orig_size: u64,
    pub stored_size: u64,
    pub crc32: u32,
}

fn validate_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name.len() > 4096 {
        return Err(ioe("条目路径长度非法"));
    }
    if name.starts_with('/') || name.contains('\\') || name.contains('\0') {
        return Err(ioe(format!("条目路径含非法字符：{name}")));
    }
    if name.split('/').any(|seg| seg == ".." || seg == ".") {
        return Err(ioe(format!("条目路径含穿越片段：{name}")));
    }
    Ok(())
}

fn derive_key(password: &str, header: &Header) -> io::Result<[u8; KEY_LEN]> {
    let params = Params::new(
        header.kdf_mem_kib,
        header.kdf_time,
        header.kdf_parallel as u32,
        Some(KEY_LEN),
    )
    .map_err(ioe)?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = [0u8; KEY_LEN];
    argon
        .hash_password_into(password.as_bytes(), &header.salt, &mut key)
        .map_err(ioe)?;
    Ok(key)
}

fn key_check(key: &[u8; KEY_LEN]) -> [u8; 8] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(KEY_CHECK_DOMAIN);
    let full = mac.finalize().into_bytes();
    let mut out = [0u8; 8];
    out.copy_from_slice(&full[..8]);
    out
}

fn nonce_of(base: &[u8; 16], counter: u64) -> [u8; 24] {
    let mut n = [0u8; 24];
    n[..16].copy_from_slice(base);
    n[16..].copy_from_slice(&counter.to_le_bytes());
    n
}

// ——— 写入 ———————————————————————————————————————————————

#[derive(Clone, Debug, Default)]
pub struct WriteOptions {
    /// `Some` 表示加密；密码不落盘，用完清零。
    pub password: Option<String>,
}

pub struct ArchiveWriter<W: Write> {
    w: W,
    cipher: Option<XChaCha20Poly1305>,
    base_nonce: [u8; 16],
    counter: u64,
    aad: [u8; HEADER_LEN],
    header: Header,
    entries: Vec<EntryIndex>,
    total_orig: u64,
    total_stored: u64,
    meta_crc: u32,
}

impl<W: Write> ArchiveWriter<W> {
    pub fn new(mut w: W, opts: WriteOptions) -> io::Result<Self> {
        let encrypted = opts.password.is_some();
        let mut header = Header::new(encrypted);
        let mut cipher = None;
        if let Some(mut password) = opts.password {
            let key = derive_key(&password, &header)?;
            password.zeroize();
            header.key_check = key_check(&key);
            cipher = Some(XChaCha20Poly1305::new_from_slice(&key).map_err(ioe)?);
        }
        let bytes = header.to_bytes();
        w.write_all(&bytes)?;
        Ok(Self {
            w,
            cipher,
            base_nonce: header.base_nonce,
            counter: 0,
            aad: bytes,
            header,
            entries: Vec::new(),
            total_orig: 0,
            total_stored: 0,
            meta_crc: 0,
        })
    }

    pub fn encrypted(&self) -> bool {
        self.header.encrypted()
    }

    /// 所有文件头之后的内容都走这里：明文直写，密文按 64KB 分块 + 2 字节长度前缀。
    fn write_enc(&mut self, data: &[u8]) -> io::Result<()> {
        if self.cipher.is_none() {
            return self.w.write_all(data);
        }
        let aad = self.aad;
        for chunk in data.chunks(CHUNK) {
            let cipher = self.cipher.as_ref().expect("checked above");
            let nonce_bytes = nonce_of(&self.base_nonce, self.counter);
            let nonce = Nonce::<XChaCha20Poly1305>::from_slice(&nonce_bytes);
            let ct = cipher
                .encrypt(
                    nonce,
                    Payload {
                        msg: chunk,
                        aad: &aad[..],
                    },
                )
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "加密失败"))?;
            self.counter += 1;
            self.w.write_all(&(ct.len() as u16).to_le_bytes())?;
            self.w.write_all(&ct)?;
        }
        Ok(())
    }

    fn frame(
        &mut self,
        kind: u8,
        method: u8,
        name: &str,
        orig_size: u64,
        stored_size: u64,
        crc: u32,
    ) -> io::Result<()> {
        validate_name(name)?;
        let name = name.as_bytes();
        let mut h = Vec::with_capacity(26 + name.len());
        h.push(kind);
        h.push(method);
        h.extend_from_slice(&0u16.to_le_bytes());
        h.extend_from_slice(&(name.len() as u16).to_le_bytes());
        h.extend_from_slice(name);
        h.extend_from_slice(&orig_size.to_le_bytes());
        h.extend_from_slice(&stored_size.to_le_bytes());
        h.extend_from_slice(&crc.to_le_bytes());
        self.write_enc(&h)
    }

    fn record(&mut self, kind: u8, name: &str, orig: u64, stored: u64, crc: u32) {
        self.entries.push(EntryIndex {
            path: name.to_string(),
            kind,
            size: orig,
            crc32: crc,
        });
        self.total_orig += orig;
        self.total_stored += stored;
        if kind == KIND_META {
            self.meta_crc = crc;
        }
    }

    /// 写一条完整在内存里的条目（meta / md / index / thumb）；`compress=true` 走 deflate。
    pub fn write_bytes(
        &mut self,
        kind: u8,
        method: u8,
        name: &str,
        data: &[u8],
        compress: bool,
    ) -> io::Result<()> {
        let mut hasher = Hasher::new();
        hasher.update(data);
        let crc = hasher.finalize();
        let payload = if compress {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data)?;
            enc.finish()?
        } else {
            data.to_vec()
        };
        let method = if compress { METHOD_DEFLATE } else { method };
        self.frame(kind, method, name, data.len() as u64, payload.len() as u64, crc)?;
        self.write_enc(&payload)?;
        self.record(kind, name, data.len() as u64, payload.len() as u64, crc);
        Ok(())
    }

    /// 写一条媒体：method=store，流式读、流式加密，不把整个文件读进内存。
    pub fn write_stream<R: Read>(
        &mut self,
        kind: u8,
        name: &str,
        r: &mut R,
        orig_size: u64,
    ) -> io::Result<u32> {
        validate_name(name)?;
        self.frame(kind, METHOD_STORE, name, orig_size, orig_size, 0)?;
        let mut hasher = Hasher::new();
        let mut left = orig_size;
        let mut buf = vec![0u8; CHUNK];
        while left > 0 {
            let n = (left as usize).min(CHUNK);
            r.read_exact(&mut buf[..n])?;
            hasher.update(&buf[..n]);
            self.write_enc(&buf[..n])?;
            left -= n as u64;
        }
        let crc = hasher.finalize();
        // CRC 写在帧头里，但我们是一边流一边算的——所以帧头里的 crc 先用 0，
        // 最终 index 里的 crc 才是权威值；读取端对流式条目用 index 中的 CRC 校验。
        // 为避免歧义，v1 规定：帧头 crc=0 的 store 条目，以 index 为准。
        self.record(kind, name, orig_size, orig_size, crc);
        Ok(crc)
    }

    pub fn finish(mut self) -> io::Result<()> {
        let index = serde_json::to_vec(&self.entries).map_err(ioe)?;
        self.write_bytes(KIND_INDEX, METHOD_DEFLATE, "xarc/index.json", &index, true)?;
        let mut tail = Vec::with_capacity(32);
        tail.extend_from_slice(b"XACE");
        tail.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        tail.extend_from_slice(&self.total_orig.to_le_bytes());
        tail.extend_from_slice(&self.total_stored.to_le_bytes());
        tail.extend_from_slice(&self.meta_crc.to_le_bytes());
        self.write_enc(&tail)?;
        self.w.flush()
    }
}

// ——— 读取 ———————————————————————————————————————————————

#[derive(Clone, Debug, Default)]
pub struct ReadOptions {
    pub password: Option<String>,
}

struct CrcSink<'a, W: Write> {
    inner: &'a mut W,
    hasher: Hasher,
    written: u64,
}

impl<W: Write> Write for CrcSink<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub struct ArchiveReader<R: Read> {
    r: R,
    cipher: Option<XChaCha20Poly1305>,
    base_nonce: [u8; 16],
    counter: u64,
    aad: [u8; HEADER_LEN],
    header: Header,
    plain: Vec<u8>,
    pos: usize,
    seen: u64,
    meta_crc: u32,
    total_orig: u64,
    total_stored: u64,
    last_crc: Option<u32>,
    finished: bool,
}

impl<R: Read> ArchiveReader<R> {
    /// 读文件头并用第一条 meta 条目打开归档；密码错误会在这里就报出来。
    pub fn open(mut r: R, opts: ReadOptions) -> io::Result<(Self, Meta)> {
        let mut raw = [0u8; HEADER_LEN];
        r.read_exact(&mut raw)?;
        let header = Header::from_bytes(&raw)?;
        let mut reader = Self {
            r,
            cipher: None,
            base_nonce: header.base_nonce,
            counter: 0,
            aad: raw,
            header: header.clone(),
            plain: Vec::new(),
            pos: 0,
            seen: 0,
            meta_crc: 0,
            total_orig: 0,
            total_stored: 0,
            last_crc: None,
            finished: false,
        };
        if header.encrypted() {
            let password = opts.password.ok_or_else(|| ioe("归档已加密，请输入密码"))?;
            let key = derive_key(&password, &header)?;
            if key_check(&key) != header.key_check {
                return Err(ioe("密码错误"));
            }
            reader.cipher = Some(XChaCha20Poly1305::new_from_slice(&key).map_err(ioe)?);
        }
        let e = reader
            .next_entry()?
            .ok_or_else(|| ioe("归档为空，没有 meta 条目"))?;
        if e.kind != KIND_META {
            return Err(ioe("第一个条目不是 meta"));
        }
        let mut buf = Vec::new();
        reader.read_entry_data(&e, &mut buf)?;
        let meta: Meta = serde_json::from_slice(&buf).map_err(ioe)?;
        Ok((reader, meta))
    }

    pub fn encrypted(&self) -> bool {
        self.header.encrypted()
    }

    /// 最近一次 `read_entry_data` 算出的 CRC，供回导时与 index 对照。
    pub fn last_crc(&self) -> Option<u32> {
        self.last_crc
    }

    fn read_enc(&mut self, out: &mut [u8]) -> io::Result<()> {
        if self.cipher.is_none() {
            return self.r.read_exact(out);
        }
        let mut filled = 0;
        while filled < out.len() {
            if self.pos >= self.plain.len() {
                let mut len = [0u8; 2];
                self.r.read_exact(&mut len)?;
                let n = u16::from_le_bytes(len) as usize;
                if n == 0 || n > CHUNK + 16 {
                    return Err(ioe("加密分块长度非法"));
                }
                let mut ct = vec![0u8; n];
                self.r.read_exact(&mut ct)?;
                let aad = self.aad;
                let cipher = self.cipher.as_ref().expect("checked above");
                let nonce_bytes = nonce_of(&self.base_nonce, self.counter);
                let nonce = Nonce::<XChaCha20Poly1305>::from_slice(&nonce_bytes);
                let pt = cipher
                    .decrypt(
                        nonce,
                        Payload {
                            msg: ct.as_slice(),
                            aad: &aad[..],
                        },
                    )
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "解密失败：数据被改动或密码错误"))?;
                self.counter += 1;
                self.plain = pt;
                self.pos = 0;
            }
            let n = (out.len() - filled).min(self.plain.len() - self.pos);
            out[filled..filled + n].copy_from_slice(&self.plain[self.pos..self.pos + n]);
            self.pos += n;
            filled += n;
        }
        Ok(())
    }

    /// 下一条条目；`None` 表示读到了尾标记（归档正常结束）。
    pub fn next_entry(&mut self) -> io::Result<Option<Entry>> {
        if self.finished {
            return Ok(None);
        }
        let mut first = [0u8; 1];
        self.read_enc(&mut first)?;
        if first[0] == MAGIC[0] {
            let mut rest = [0u8; 3];
            self.read_enc(&mut rest)?;
            if &rest == b"ACE" {
                let mut tail = [0u8; 28];
                self.read_enc(&mut tail)?;
                let count = u64::from_le_bytes(tail[0..8].try_into().unwrap());
                let orig = u64::from_le_bytes(tail[8..16].try_into().unwrap());
                let stored = u64::from_le_bytes(tail[16..24].try_into().unwrap());
                let crc = u32::from_le_bytes(tail[24..28].try_into().unwrap());
                self.finished = true;
                if count != self.seen {
                    return Err(ioe(format!("条目数不符：头声明 {count}，实际 {}", self.seen)));
                }
                if orig != self.total_orig || stored != self.total_stored {
                    return Err(ioe("归档字节数不符，文件可能不完整"));
                }
                if crc != self.meta_crc {
                    return Err(ioe("meta 校验失败"));
                }
                return Ok(None);
            }
        }
        // 帧布局：kind | method | flags(2) | name_len(2) | name | orig(8) | stored(8) | crc(4)
        // 名字紧跟长度字段，不是在所有定长字段之后——这里早期版本算错过位置。
        let mut head = [0u8; 5];
        self.read_enc(&mut head)?;
        let method = head[0];
        let _flags = u16::from_le_bytes([head[1], head[2]]);
        let name_len = u16::from_le_bytes([head[3], head[4]]) as usize;
        if name_len == 0 || name_len > 4096 {
            return Err(ioe("条目名长度非法"));
        }
        let mut name = vec![0u8; name_len];
        self.read_enc(&mut name)?;
        let name = String::from_utf8(name).map_err(|_| ioe("条目名不是 UTF-8"))?;
        validate_name(&name)?;
        let mut tail = [0u8; 20];
        self.read_enc(&mut tail)?;
        let orig_size = u64::from_le_bytes(tail[0..8].try_into().unwrap());
        let stored_size = u64::from_le_bytes(tail[8..16].try_into().unwrap());
        let crc32 = u32::from_le_bytes(tail[16..20].try_into().unwrap());
        self.seen += 1;
        Ok(Some(Entry {
            kind: first[0],
            method,
            name,
            orig_size,
            stored_size,
            crc32,
        }))
    }

    /// 把一条条目的数据解到 `out`，同时校验 CRC。
    pub fn read_entry_data(&mut self, e: &Entry, out: &mut impl Write) -> io::Result<()> {
        if e.method == METHOD_DEFLATE {
            let mut payload = Vec::with_capacity(e.stored_size as usize);
            self.read_enc_vec(e.stored_size, &mut payload)?;
            let mut sink = CrcSink {
                inner: out,
                hasher: Hasher::new(),
                written: 0,
            };
            let mut dec = DeflateDecoder::new(&payload[..]);
            io::copy(&mut dec, &mut sink)?;
            if sink.hasher.finalize() != e.crc32 || sink.written != e.orig_size {
                return Err(ioe(format!("条目 {} 校验失败", e.name)));
            }
            self.total_orig += e.orig_size;
            self.total_stored += e.stored_size;
            if e.kind == KIND_META {
                self.meta_crc = e.crc32;
            }
            self.last_crc = Some(e.crc32);
            return Ok(());
        }
        if e.method != METHOD_STORE {
            return Err(ioe(format!("不支持的压缩方式：{}", e.method)));
        }
        let mut hasher = Hasher::new();
        let mut left = e.stored_size;
        let mut buf = vec![0u8; CHUNK];
        while left > 0 {
            let n = (left as usize).min(CHUNK);
            self.read_enc(&mut buf[..n])?;
            out.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            left -= n as u64;
        }
        // 流媒体条目的帧头 crc 恒为 0，真实 crc 在 index 里；读取方应在读完 index 后统一校验。
        let crc = hasher.finalize();
        if e.crc32 != 0 && crc != e.crc32 {
            return Err(ioe(format!("条目 {} 校验失败", e.name)));
        }
        if e.kind == KIND_META {
            self.meta_crc = crc;
        }
        self.total_orig += e.orig_size;
        self.total_stored += e.stored_size;
        self.last_crc = Some(crc);
        Ok(())
    }

    fn read_enc_vec(&mut self, n: u64, out: &mut Vec<u8>) -> io::Result<()> {
        let mut left = n;
        let mut buf = vec![0u8; CHUNK];
        while left > 0 {
            let k = (left as usize).min(CHUNK);
            self.read_enc(&mut buf[..k])?;
            out.extend_from_slice(&buf[..k]);
            left -= k as u64;
        }
        Ok(())
    }

    /// 读完剩下的所有条目和尾标记；返回 index 条目表（如果存在）。
    pub fn drain(&mut self) -> io::Result<Vec<EntryIndex>> {
        let mut index = Vec::new();
        while let Some(e) = self.next_entry()? {
            if e.kind == KIND_INDEX {
                let mut buf = Vec::new();
                self.read_entry_data(&e, &mut buf)?;
                index = serde_json::from_slice(&buf).map_err(ioe)?;
            } else {
                // 调用方通常已经逐个读走数据；这里只跳过未读的负载。
                let mut sink = io::sink();
                self.read_entry_data(&e, &mut sink)?;
            }
        }
        Ok(index)
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn tmp() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "xarc-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn post() -> Post {
        Post {
            id: "1".into(),
            sn: "alice".into(),
            name: "爱丽丝".into(),
            text: "你好 #tag".into(),
            iso: "2026-12-09T00:00:00Z".into(),
            date: "2026-12-09".into(),
            fav: 3,
            rt: 1,
            reply: 0,
            views: 10,
            media: Vec::new(),
            imported_at: String::new(),
            gone: false,
        }
    }

    fn meta() -> Meta {
        Meta {
            schema: "x-likes-meta".into(),
            version: 1,
            exported_at: "2026-12-09T00:00:00Z".into(),
            app_version: "0.1.0".into(),
            post_count: 1,
            posts: vec![post()],
            missing_media: Vec::new(),
            source: None,
            scope: Some("all".into()),
            media_count: Some(1),
        }
    }

    fn build(path: &PathBuf, password: Option<&str>) {
        let mut w = ArchiveWriter::new(
            File::create(path).unwrap(),
            WriteOptions {
                password: password.map(str::to_string),
            },
        )
        .unwrap();
        let mj = serde_json::to_vec(&meta()).unwrap();
        w.write_bytes(KIND_META, METHOD_DEFLATE, "meta.json", &mj, true)
            .unwrap();
        w.write_bytes(KIND_MD, METHOD_DEFLATE, "alice/status/1.md", b"# hi", true)
            .unwrap();
        let mut media = &b"0123456789"[..];
        w.write_stream(KIND_MEDIA, "alice/status/1_01.jpg", &mut media, 10)
            .unwrap();
        w.finish().unwrap();
    }

    #[test]
    fn plain_roundtrip() {
        let p = tmp().join("plain.xarc");
        build(&p, None);
        let (mut r, got) = ArchiveReader::open(File::open(&p).unwrap(), ReadOptions::default())
            .unwrap();
        assert_eq!(got.posts.len(), 1);
        assert_eq!(got.posts[0].text, "你好 #tag");
        let mut md = Vec::new();
        let mut media = Vec::new();
        let mut n = 0;
        while let Some(e) = r.next_entry().unwrap() {
            n += 1;
            if e.kind == KIND_MD {
                r.read_entry_data(&e, &mut md).unwrap();
            } else if e.kind == KIND_MEDIA {
                r.read_entry_data(&e, &mut media).unwrap();
            } else {
                r.read_entry_data(&e, &mut io::sink()).unwrap();
            }
        }
        assert_eq!(n, 3);
        assert_eq!(md, b"# hi");
        assert_eq!(media, b"0123456789");
    }

    #[test]
    fn password_roundtrip_and_wrong_password() {
        let p = tmp().join("secret.xarc");
        build(&p, Some("正确的密码"));
        let bad = ArchiveReader::open(
            File::open(&p).unwrap(),
            ReadOptions {
                password: Some("错密码".into()),
            },
        );
        assert!(bad.is_err());
        let (mut r, got) = ArchiveReader::open(
            File::open(&p).unwrap(),
            ReadOptions {
                password: Some("正确的密码".into()),
            },
        )
        .unwrap();
        assert_eq!(got.posts.len(), 1);
        let mut media = Vec::new();
        while let Some(e) = r.next_entry().unwrap() {
            if e.kind == KIND_MEDIA {
                r.read_entry_data(&e, &mut media).unwrap();
            } else {
                r.read_entry_data(&e, &mut io::sink()).unwrap();
            }
        }
        assert_eq!(media, b"0123456789");
    }

    #[test]
    fn tampered_header_or_ciphertext_is_rejected() {
        let p = tmp().join("tamper.xarc");
        build(&p, Some("pw"));
        let mut bytes = fs::read(&p).unwrap();
        bytes[4] ^= 0x01;
        let bad = tmp().join("bad-header.xarc");
        fs::write(&bad, bytes).unwrap();
        assert!(ArchiveReader::open(
            File::open(&bad).unwrap(),
            ReadOptions {
                password: Some("pw".into())
            }
        )
        .is_err());

        let mut bytes = fs::read(&p).unwrap();
        bytes[100] ^= 0x01;
        let bad = tmp().join("bad-body.xarc");
        fs::write(&bad, bytes).unwrap();
        let r = ArchiveReader::open(
            File::open(&bad).unwrap(),
            ReadOptions {
                password: Some("pw".into()),
            },
        );
        match r {
            Ok((mut reader, _)) => {
                let mut any_err = false;
                loop {
                    match reader.next_entry() {
                        Ok(Some(e)) => {
                            if reader.read_entry_data(&e, &mut io::sink()).is_err() {
                                any_err = true;
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            any_err = true;
                            break;
                        }
                    }
                }
                assert!(any_err);
            }
            Err(_) => {}
        }
    }

    #[test]
    fn truncated_archive_is_detected() {
        let p = tmp().join("trunc.xarc");
        build(&p, None);
        let bytes = fs::read(&p).unwrap();
        fs::write(&p, &bytes[..bytes.len() - 10]).unwrap();
        let (mut r, _) = ArchiveReader::open(File::open(&p).unwrap(), ReadOptions::default())
            .unwrap();
        let mut err = false;
        loop {
            match r.next_entry() {
                Ok(None) => break,
                Ok(Some(e)) => {
                    let _ = r.read_entry_data(&e, &mut io::sink());
                }
                Err(_) => {
                    err = true;
                    break;
                }
            }
        }
        assert!(err);
    }

    #[test]
    fn path_traversal_is_rejected() {
        let p = tmp().join("evil.xarc");
        let mut w = ArchiveWriter::new(File::create(&p).unwrap(), WriteOptions::default()).unwrap();
        let mj = serde_json::to_vec(&meta()).unwrap();
        w.write_bytes(KIND_META, METHOD_DEFLATE, "meta.json", &mj, true)
            .unwrap();
        assert!(w
            .write_bytes(KIND_MD, METHOD_DEFLATE, "../escape.md", b"x", true)
            .is_err());
        assert!(validate_name("a\\b.md").is_err());
    }
}
