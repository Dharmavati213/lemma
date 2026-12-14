//! Files and images attached to an agent prompt (chooser, drop, paste).

use super::PromptBlock;
use adw::prelude::*;
use std::path::Path;

pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024 / 4 * 3;
pub const MAX_IMAGE_SIDE: u32 = 8000;
pub const RESIZE_SIDE: u32 = 1568;
const MIN_SIDE: u32 = 256;
pub const MAX_IMAGE_FILE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_TEXT_BYTES: usize = 512 * 1024;
pub const MAX_EMBEDDED_DOCUMENT_BYTES: usize = 20 * 1024 * 1024;
const SNIFF_BYTES: usize = 4096;
pub const THUMBNAIL_SIDE: u32 = 160;
const SENT_AS_IS: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

macro_rules! one_liners {
    ($($it:item)*) => { $($it)* };
}

#[derive(Clone, Debug)]
pub struct Attachment {
    pub name: String,
    pub detail: String,
    pub block: PromptBlock,
    pub thumbnail: Option<gdk::Texture>,
}

impl Attachment {
    one_liners! {
        pub fn icon_name(&self) -> &'static str { match &self.block { PromptBlock::Image { .. } => "image-x-generic-symbolic", PromptBlock::Document { mime, .. } if !mime.starts_with("text/") => "x-office-document-symbolic", _ => "text-x-generic-symbolic" } }
        pub fn is_link(&self) -> bool { matches!(&self.block, PromptBlock::Document { data, .. } if data.is_empty()) }
        pub fn same_file(&self, other: &Attachment) -> bool { fn u(b: &PromptBlock) -> Option<&str> { match b { PromptBlock::Image { uri, .. } | PromptBlock::Document { uri, .. } | PromptBlock::Resource { uri, .. } => Some(uri.as_str()), PromptBlock::Text(_) => None } } matches!((u(&self.block), u(&other.block)), (Some(a), Some(b)) if !a.is_empty() && a == b) }
    }
}

one_liners! {
    fn iec(n: usize) -> glib::GString { glib::format_size_full(n as u64, glib::FormatSizeFlags::IEC_UNITS) }
    fn tex_size(t: &gdk::Texture) -> (u32, u32) { (u32::try_from(t.width()).unwrap_or(0), u32::try_from(t.height()).unwrap_or(0)) }
    fn looks_like_text(head: &[u8]) -> bool { !head.contains(&0) && std::str::from_utf8(head).map_or_else(|e| e.error_len().is_none(), |_| true) }
    fn text_of(data: Vec<u8>) -> Option<String> { String::from_utf8(data).ok().filter(|t| !t.contains('\0')) }
    fn text_mime<'a>(name: &str, guessed: &'a str) -> &'a str { match super::panel::mime_for(Path::new(name)) { "text/plain" if guessed.starts_with("text/") || guessed.ends_with("json") || guessed.ends_with("xml") => guessed, m => m } }
    pub fn guess_mime(name: &str, data: &[u8]) -> String { if cfg!(windows) && let Some(m) = sniffed_mime(data) { return m.to_owned(); } let (ct, _) = gio::content_type_guess(Some(Path::new(name)), &data[..data.len().min(SNIFF_BYTES)]); gio::content_type_get_mime_type(&ct).map_or_else(|| ct.to_string(), |m| m.to_string()) }
    fn sniffed_mime(data: &[u8]) -> Option<&'static str> { const S: &[(&[u8], &str)] = &[(b"\x89PNG\r\n\x1a\n", "image/png"), (b"\xff\xd8\xff", "image/jpeg"), (b"GIF87a", "image/gif"), (b"GIF89a", "image/gif"), (b"%PDF-", "application/pdf")]; S.iter().find_map(|&(s, m)| data.starts_with(s).then_some(m)).or_else(|| (data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP").then_some("image/webp")) }
    pub fn fit(w: u32, h: u32, max_side: u32) -> (u32, u32) { let long = w.max(h); if long <= max_side || long == 0 { return (w, h); } let sc = |n: u32| u32::try_from((u64::from(n) * u64::from(max_side) + u64::from(long) / 2) / u64::from(long)).unwrap_or(max_side).max(1); (sc(w), sc(h)) }
}

fn link_or_err(
    name: String,
    uri: String,
    mime: String,
    size: usize,
    (limit, kind, plural): (usize, &str, &str),
    embed_only: bool,
) -> Result<Attachment, String> {
    if embed_only {
        return Err(format!(
            "{name} is too large for the Anthropic API ({}; it takes {plural} up to {}). \
             The ACP agents (Claude Code, Codex, …) take {plural} of any size.",
            iec(size),
            iec(limit)
        ));
    }
    let detail = format!(
        "{kind} · {} · sent as a link: the agent opens the file itself",
        glib::format_size(size as u64)
    );
    Ok(Attachment {
        name,
        detail,
        block: PromptBlock::Document {
            uri,
            mime,
            data: Vec::new(),
        },
        thumbnail: None,
    })
}

pub async fn from_file(file: &gio::File, embed_only: bool) -> Result<Attachment, String> {
    let prio = glib::Priority::DEFAULT;
    let info = file
        .query_info_future(
            "standard::type,standard::size,standard::display-name",
            gio::FileQueryInfoFlags::NONE,
            prio,
        )
        .await
        .map_err(|e| format!("Could not attach {}: {e}", file.parse_name()))?;
    let name = info.display_name().to_string();
    match info.file_type() {
        gio::FileType::Directory => {
            return Err(format!("{name} is a folder; only files can be attached"));
        }
        gio::FileType::Special => {
            return Err(format!("{name} is not a regular file; it was not attached"));
        }
        _ => {}
    }
    let size = usize::try_from(info.size()).unwrap_or(usize::MAX);
    let stream = file
        .read_future(prio)
        .await
        .map_err(|e| format!("Could not attach {name}: {e}"))?;
    let mut head = Vec::with_capacity(SNIFF_BYTES);
    while head.len() < SNIFF_BYTES {
        let b = stream
            .read_bytes_future(SNIFF_BYTES - head.len(), prio)
            .await
            .map_err(|e| format!("Could not attach {name}: {e}"))?;
        if b.is_empty() {
            break;
        }
        head.extend_from_slice(&b);
    }
    let _ = stream.close_future(prio).await;
    let (uri, mime) = (file.uri().to_string(), guess_mime(&name, &head));
    let load = async || {
        file.load_contents_future()
            .await
            .map(|(b, _)| b.to_vec())
            .map_err(|e| format!("Could not attach {name}: {e}"))
    };
    if mime.starts_with("image/") && mime != "image/svg+xml" {
        if size > MAX_IMAGE_FILE_BYTES {
            return Err(format!(
                "{name} is too large to attach ({}; images up to {})",
                iec(size),
                iec(MAX_IMAGE_FILE_BYTES)
            ));
        }
        let (data, m, n, u) = (load().await?, mime, name.clone(), uri);
        return gio::spawn_blocking(move || {
            let bytes = glib::Bytes::from_owned(data);
            let tex = gdk::Texture::from_bytes(&bytes).map_err(|e| e.to_string())?;
            encode_image(&tex, Some((bytes, &m)), n, u)
        })
        .await
        .map_err(|_| format!("Could not read the image {name}"))?
        .map_err(|e| format!("Could not attach the image {name}: {e}"));
    }
    if mime == "application/pdf" {
        if size <= MAX_EMBEDDED_DOCUMENT_BYTES {
            let data = load().await?;
            let detail = format!("PDF document · {}", glib::format_size(data.len() as u64));
            return Ok(Attachment {
                name,
                detail,
                block: PromptBlock::Document { uri, mime, data },
                thumbnail: None,
            });
        }
        return link_or_err(
            name,
            uri,
            mime,
            size,
            (MAX_EMBEDDED_DOCUMENT_BYTES, "PDF document", "PDFs"),
            embed_only,
        );
    }
    let not_sup = || format!("{name} is not a text file, an image or a PDF; it was not attached");
    let tm = text_mime(&name, &mime).to_owned();
    if size <= MAX_TEXT_BYTES {
        let text = text_of(load().await?).ok_or_else(not_sup)?;
        let detail = format!("Text · {}", glib::format_size(text.len() as u64));
        return Ok(Attachment {
            name,
            detail,
            block: PromptBlock::Resource {
                uri,
                mime: tm,
                text,
            },
            thumbnail: None,
        });
    }
    if !looks_like_text(&head) {
        return Err(not_sup());
    }
    link_or_err(
        name,
        uri,
        tm,
        size,
        (MAX_TEXT_BYTES, "Text", "text files"),
        embed_only,
    )
}

pub async fn from_texture(texture: gdk::Texture) -> Result<Attachment, String> {
    gio::spawn_blocking(move || encode_image(&texture, None, "Pasted image".into(), String::new()))
        .await
        .map_err(|_| "Could not read the pasted image".to_owned())?
}

pub async fn thumbnail(data: Vec<u8>) -> Option<gdk::Texture> {
    gio::spawn_blocking(move || {
        Some(scaled(
            &gdk::Texture::from_bytes(&glib::Bytes::from_owned(data)).ok()?,
            THUMBNAIL_SIDE,
        ))
    })
    .await
    .ok()
    .flatten()
}

fn encode_image(
    tex: &gdk::Texture,
    orig: Option<(glib::Bytes, &str)>,
    name: String,
    uri: String,
) -> Result<Attachment, String> {
    let ((w, h), thumb) = (tex_size(tex), Some(scaled(tex, THUMBNAIL_SIDE)));
    let long = w.max(h);
    let (data, mime, sz, scaled_from) = match orig {
        Some((b, m))
            if SENT_AS_IS.contains(&m) && b.len() <= MAX_IMAGE_BYTES && long <= MAX_IMAGE_SIDE =>
        {
            (b.to_vec(), m.to_owned(), (w, h), None)
        }
        orig => {
            let cap = if orig.is_some_and(|(b, _)| b.len() > MAX_IMAGE_BYTES) {
                RESIZE_SIDE
            } else {
                MAX_IMAGE_SIDE
            };
            let mut cur = long.min(cap).max(1);
            let (png, sz) = loop {
                let img = scaled(tex, cur);
                let png = img.save_to_png_bytes();
                if png.len() <= MAX_IMAGE_BYTES {
                    break (png.to_vec(), tex_size(&img));
                }
                if cur <= MIN_SIDE {
                    return Err("it is too large, even scaled down".into());
                }
                cur = if cur > RESIZE_SIDE {
                    RESIZE_SIDE
                } else {
                    (cur * 3 / 4).max(MIN_SIDE)
                };
            };
            (
                png,
                "image/png".into(),
                sz,
                (sz.0.max(sz.1) < long).then_some((w, h)),
            )
        }
    };
    let kind = mime
        .strip_prefix("image/")
        .unwrap_or("image")
        .to_uppercase();
    let mut detail = format!(
        "{kind} image · {} × {} · {}",
        sz.0,
        sz.1,
        glib::format_size(data.len() as u64)
    );
    if let Some((ow, oh)) = scaled_from {
        detail.push_str(&format!(" (scaled down from {ow} × {oh})"));
    }
    Ok(Attachment {
        name,
        detail,
        block: PromptBlock::Image { uri, mime, data },
        thumbnail: thumb,
    })
}

pub fn scaled(texture: &gdk::Texture, max_side: u32) -> gdk::Texture {
    let (w, h) = tex_size(texture);
    let (nw, nh) = fit(w, h, max_side);
    if (nw, nh) == (w, h) || w == 0 || h == 0 {
        return texture.clone();
    }
    let mut dl = gdk::TextureDownloader::new(texture);
    dl.set_format(gdk::MemoryFormat::R8g8b8a8Premultiplied);
    let (px, stride) = dl.download_bytes();
    let out = downscale_rgba(&px, stride, w, h, nw, nh);
    let (iw, ih) = (
        i32::try_from(nw).unwrap_or(i32::MAX),
        i32::try_from(nh).unwrap_or(i32::MAX),
    );
    gdk::MemoryTexture::new(
        iw,
        ih,
        gdk::MemoryFormat::R8g8b8a8Premultiplied,
        &glib::Bytes::from_owned(out),
        nw as usize * 4,
    )
    .upcast()
}

pub fn downscale_rgba(src: &[u8], stride: usize, w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    let (w, h, nw, nh) = (
        w as usize,
        h as usize,
        nw.max(1) as usize,
        nh.max(1) as usize,
    );
    let span = |i: usize, n: usize, tot: usize| {
        let s = i * tot / n;
        (s, ((i + 1) * tot / n).max(s + 1).min(tot))
    };
    let (mut out, mut sums) = (vec![0u8; nw * nh * 4], vec![0u64; nw * 4]);
    for ty in 0..nh {
        let (y0, y1) = span(ty, nh, h);
        sums.fill(0);
        for y in y0..y1 {
            let row = &src[y * stride..y * stride + w * 4];
            for tx in 0..nw {
                let (x0, x1) = span(tx, nw, w);
                let sum = &mut sums[tx * 4..tx * 4 + 4];
                for px in row[x0 * 4..x1 * 4].as_chunks::<4>().0 {
                    for (s, &p) in sum.iter_mut().zip(px) {
                        *s += u64::from(p);
                    }
                }
            }
        }
        for tx in 0..nw {
            let (x0, x1) = span(tx, nw, w);
            let area = ((x1 - x0) * (y1 - y0)) as u64;
            let dst = &mut out[(ty * nw + tx) * 4..(ty * nw + tx) * 4 + 4];
            for (t, &s) in dst.iter_mut().zip(&sums[tx * 4..tx * 4 + 4]) {
                *t = u8::try_from((s + area / 2) / area).unwrap_or(u8::MAX);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[rustfmt::skip]
    fn attach_helpers() {
        for (w, h, m, e) in [(4000,3000,1568,(1568,1176)), (3000,4000,1568,(1176,1568)), (800,600,1568,(800,600)), (10_000,1,100,(100,1)), (0,0,100,(0,0))] {
            assert_eq!(fit(w, h, m), e);
        }
        let src: Vec<u8> = vec![0,0,0,255, 100,100,100,255, 10,20,30,40, 10,20,30,40, 200,200,200,255, 100,100,100,255, 10,20,30,40, 10,20,30,40];
        let out = downscale_rgba(&src, 16, 4, 2, 2, 1);
        assert_eq!(out, [100, 100, 100, 255, 10, 20, 30, 40]);
        let padded: Vec<u8> = src.chunks(16).flat_map(|r| r.iter().copied().chain([9; 8])).collect();
        assert_eq!((downscale_rgba(&padded, 24, 4, 2, 2, 1), downscale_rgba(&[60u8; 60], 20, 5, 3, 2, 2)), (out, vec![60u8; 16]));
        assert!(looks_like_text(b"\\documentclass{article}") && looks_like_text(&"é".as_bytes()[..1]));
        assert!(!looks_like_text(&[b'a', 0xff, b'b']) && !looks_like_text(b"PK\x03\x04\0\0"));
        assert_eq!((text_of(b"\\section{A}".to_vec()).as_deref(), text_of(vec![0xff, 0xfe]), text_of(b"a\0b".to_vec())), (Some("\\section{A}"), None, None));
        for (b, e) in [
            (b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".as_slice(), Some("image/png")), (b"\xff\xd8\xff\xe0\0\x10JFIF", Some("image/jpeg")),
            (b"GIF89a\x01\0\x01\0", Some("image/gif")), (b"GIF87a", Some("image/gif")), (b"RIFF\x24\0\0\0WEBPVP8 ", Some("image/webp")),
            (b"%PDF-1.7\n", Some("application/pdf")), (b"RIFF\x24\0\0\0WAVEfmt ", None), (b"RIFF", None), (b"\\documentclass{article}", None), (b"", None),
        ] { assert_eq!(sniffed_mime(b), e); }
        if cfg!(windows) {
            assert_eq!((guess_mime("figure.dat", b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"), guess_mime("paper", b"%PDF-1.4\n")), ("image/png".into(), "application/pdf".into()));
        }
        for (n, g, e) in [("main.tex","text/x-tex","text/x-tex"), ("refs.bib","text/x-bibtex","text/x-bibtex"), ("data.csv","text/csv","text/csv"), ("notes","application/octet-stream","text/plain"), ("a.json","application/json","application/json")] {
            assert_eq!(text_mime(n, g), e);
        }
    }
}
