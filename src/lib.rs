//! Render HTML and CSS to PNG with Takumi.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::ffi::{CStr, CString, c_char, c_int};
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Mutex;
use takumi::prelude::{
    Bitmap, FontResource, Fonts, FromHtmlOptions, OutputFormat, RenderOptions, StyleSheet, Viewport,
};
use takumi::unstable::html::parse_html;
use takumi::{render, write_image};
use walkdir::WalkDir;

/// Default social-preview width in pixels.
pub const DEFAULT_WIDTH: u32 = 1200;

/// Default social-preview height in pixels.
pub const DEFAULT_HEIGHT: u32 = 630;

/// A batch of HTML files to render.
#[derive(Debug, Deserialize)]
pub struct Manifest {
    /// Additional font directories, resolved from the current working directory.
    #[serde(default)]
    pub fonts: Vec<PathBuf>,
    /// Cards to render in order.
    pub cards: Vec<Card>,
}

/// One HTML input and PNG output pair.
#[derive(Debug, Deserialize)]
pub struct Card {
    /// HTML file to read.
    pub input: PathBuf,
    /// PNG file to write.
    pub output: PathBuf,
    /// Optional width. Defaults to [`DEFAULT_WIDTH`].
    #[serde(default)]
    pub width: Option<u32>,
    /// Optional height. Defaults to [`DEFAULT_HEIGHT`].
    #[serde(default)]
    pub height: Option<u32>,
}

/// Load a JSON batch manifest.
pub fn read_manifest(path: &Path) -> Result<Manifest> {
    let source =
        fs::read_to_string(path).with_context(|| format!("read manifest {}", path.display()))?;
    serde_json::from_str(&source).with_context(|| format!("parse manifest {}", path.display()))
}

/// Register every supported font file in the given directories.
///
/// Directories are read recursively in path order. At least one font file is
/// required because Takumi does not load system fonts.
pub fn load_fonts(directories: &[PathBuf]) -> Result<Fonts> {
    if directories.is_empty() {
        bail!("provide at least one --fonts-dir");
    }

    let mut fonts = Fonts::default();
    let mut registered = 0usize;

    for directory in directories {
        for entry in WalkDir::new(directory).sort_by_file_name() {
            let entry = entry.with_context(|| format!("walk {}", directory.display()))?;
            if !entry.file_type().is_file() || !is_font(entry.path()) {
                continue;
            }

            let path = entry.path();
            let bytes = fs::read(path).with_context(|| format!("read font {}", path.display()))?;
            fonts
                .register(FontResource::new(bytes))
                .with_context(|| format!("register font {}", path.display()))?;
            registered += 1;
        }
    }

    if registered == 0 {
        bail!("no .ttf, .otf, .ttc, .woff, or .woff2 fonts found");
    }

    Ok(fonts)
}

/// Render one HTML string to an RGBA bitmap.
fn render_bitmap(html: &str, width: u32, height: u32, fonts: &Fonts) -> Result<Bitmap> {
    let parsed = parse_html(html, FromHtmlOptions::default()).context("parse HTML")?;
    let stylesheet = StyleSheet::parse(&parsed.css.join("\n")).context("parse CSS")?;
    let options = RenderOptions::builder()
        .viewport(Viewport::new((width, height)))
        .node(parsed.node)
        .fonts(fonts)
        .stylesheet(stylesheet.into())
        .build();
    render(options).context("render HTML")
}

/// Render one HTML string to PNG bytes.
pub fn render_html(html: &str, width: u32, height: u32, fonts: &Fonts) -> Result<Vec<u8>> {
    let image = render_bitmap(html, width, height, fonts)?;
    let mut png = Vec::new();
    write_image(&image, &mut png, OutputFormat::Png).context("encode PNG")?;
    Ok(png)
}

/// Read an HTML file, render it, and write a PNG.
pub fn render_file(
    input: &Path,
    output: &Path,
    width: u32,
    height: u32,
    fonts: &Fonts,
) -> Result<()> {
    let html =
        fs::read_to_string(input).with_context(|| format!("read HTML {}", input.display()))?;
    let png = render_html(&html, width, height, fonts)
        .with_context(|| format!("render {}", input.display()))?;
    write_png(output, &png)
}

/// Write PNG bytes, creating parent directories as needed.
pub fn write_png(output: &Path, png: &[u8]) -> Result<()> {
    if let Some(parent) = output.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("create output directory {}", parent.display()))?;
    }

    fs::write(output, png).with_context(|| format!("write {}", output.display()))
}

fn is_font(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("ttf" | "otf" | "ttc" | "woff" | "woff2")
    )
}

pub const TAKUMI_ABI_VERSION: u32 = 1;

#[repr(C)]
pub struct TakumiHandle {
    fonts: Mutex<Fonts>,
}

unsafe fn set_error(err_out: *mut *mut c_char, message: impl Into<String>) {
    if err_out.is_null() {
        return;
    }
    let cleaned = message.into().replace('\0', " ");
    let text = CString::new(cleaned)
        .unwrap_or_else(|_| CString::new("takumi error").expect("static error string"));
    unsafe {
        *err_out = text.into_raw();
    }
}

unsafe fn cstr_to_str<'a>(ptr: *const c_char, name: &str) -> Result<&'a str> {
    if ptr.is_null() {
        bail!("{name} is null");
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .with_context(|| format!("{name} is not valid UTF-8"))
}

#[unsafe(no_mangle)]
pub extern "C" fn takumi_abi_version() -> u32 {
    TAKUMI_ABI_VERSION
}

#[unsafe(no_mangle)]
pub extern "C" fn takumi_new(
    font_dirs: *const *const c_char,
    font_dir_count: usize,
    err_out: *mut *mut c_char,
) -> *mut TakumiHandle {
    if !err_out.is_null() {
        unsafe {
            *err_out = ptr::null_mut();
        }
    }
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<*mut TakumiHandle> {
        if font_dir_count > 0 && font_dirs.is_null() {
            bail!("font_dirs is null");
        }
        let mut dirs = Vec::with_capacity(font_dir_count);
        for index in 0..font_dir_count {
            let ptr = unsafe { *font_dirs.add(index) };
            let dir = unsafe { cstr_to_str(ptr, "font_dirs entry") }?;
            if dir.is_empty() {
                bail!("font_dirs entry {index} is empty");
            }
            dirs.push(PathBuf::from(dir));
        }
        let fonts = load_fonts(&dirs)?;
        Ok(Box::into_raw(Box::new(TakumiHandle {
            fonts: Mutex::new(fonts),
        })))
    }));
    match result {
        Ok(Ok(handle)) => handle,
        Ok(Err(err)) => {
            unsafe {
                set_error(err_out, format!("{err:#}"));
            }
            ptr::null_mut()
        }
        Err(_) => {
            unsafe {
                set_error(err_out, "panic in takumi_new");
            }
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn takumi_free(handle: *mut TakumiHandle) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        drop(Box::from_raw(handle));
    }));
}

#[unsafe(no_mangle)]
pub extern "C" fn takumi_render_html_to_file(
    handle: *mut TakumiHandle,
    html: *const u8,
    html_len: usize,
    width: u32,
    height: u32,
    output_path: *const c_char,
    err_out: *mut *mut c_char,
) -> c_int {
    if !err_out.is_null() {
        unsafe {
            *err_out = ptr::null_mut();
        }
    }
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<()> {
        if handle.is_null() {
            bail!("takumi handle is null");
        }
        let html = if html_len == 0 {
            ""
        } else {
            if html.is_null() {
                bail!("html is null");
            }
            let bytes = unsafe { std::slice::from_raw_parts(html, html_len) };
            std::str::from_utf8(bytes).context("html is not valid UTF-8")?
        };
        let output_path = unsafe { cstr_to_str(output_path, "output_path") }?;
        if output_path.is_empty() {
            bail!("output_path is empty");
        }
        let fonts = unsafe { &*handle }
            .fonts
            .lock()
            .map_err(|_| anyhow::anyhow!("takumi handle lock poisoned"))?;
        let png = render_html(html, width, height, &fonts)?;
        write_png(Path::new(output_path), &png)
    }));
    match result {
        Ok(Ok(())) => 0,
        Ok(Err(err)) => {
            unsafe {
                set_error(err_out, format!("{err:#}"));
            }
            -1
        }
        Err(_) => {
            unsafe {
                set_error(err_out, "panic in takumi_render_html_to_file");
            }
            -1
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn takumi_string_free(text: *mut c_char) {
    if text.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        drop(CString::from_raw(text));
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn background_pixel(html: &str) -> [u8; 4] {
        let image = render_bitmap(html, 10, 10, &Fonts::default()).unwrap();
        image.as_raw()[..4].try_into().unwrap()
    }

    #[test]
    fn applies_style_blocks_in_the_head() {
        let pixel = background_pixel(
            r#"<html><head><style>
                html, body { margin: 0; padding: 0; width: 100%; height: 100% }
                div { width: 100%; height: 100%; background: #123456 }
            </style></head><body><div></div></body></html>"#,
        );

        assert_eq!(pixel, [0x12, 0x34, 0x56, 0xff]);
    }

    #[test]
    fn applies_style_blocks_in_the_body() {
        let pixel = background_pixel(
            r#"<html><body><style>
                html, body { margin: 0; padding: 0; width: 100%; height: 100% }
                div { width: 100%; height: 100%; background: #123456 }
            </style><div></div></body></html>"#,
        );

        assert_eq!(pixel, [0x12, 0x34, 0x56, 0xff]);
    }

    #[test]
    fn later_style_blocks_win_on_ties() {
        let pixel = background_pixel(
            r#"<html><head>
                <style>html, body { margin: 0; width: 100%; height: 100% } div { width: 100%; height: 100%; background: #123456 }</style>
                <style>div { background: #654321 }</style>
            </head><body><div></div></body></html>"#,
        );

        assert_eq!(pixel, [0x65, 0x43, 0x21, 0xff]);
    }

    #[test]
    fn renders_a_png_without_text() {
        let fonts = Fonts::default();
        let png = render_html(
            r#"<div style="width:100%;height:100%;background:#ff0000"></div>"#,
            10,
            10,
            &fonts,
        )
        .unwrap();

        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 10);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 10);
    }

    #[test]
    fn parses_a_manifest() {
        let manifest: Manifest = serde_json::from_str(
            r#"{
                "fonts": ["fonts"],
                "cards": [
                    {"input": "in.html", "output": "out.png"},
                    {"input": "wide.html", "output": "wide.png", "width": 800, "height": 400}
                ]
            }"#,
        )
        .unwrap();

        assert_eq!(manifest.fonts, [PathBuf::from("fonts")]);
        assert_eq!(manifest.cards.len(), 2);
        assert_eq!(manifest.cards[0].width, None);
        assert_eq!(manifest.cards[1].width, Some(800));
    }

    #[test]
    fn rejects_an_empty_font_directory() {
        let directory = tempfile::tempdir().unwrap();
        let error = load_fonts(&[directory.path().to_path_buf()]).err().unwrap();
        assert!(error.to_string().contains("no .ttf"));
    }

    #[test]
    fn requires_a_font_directory() {
        let error = load_fonts(&[]).err().unwrap();
        assert!(error.to_string().contains("--fonts-dir"));
    }

    #[test]
    fn ffi_reports_errors_and_frees_strings() {
        let mut err: *mut c_char = ptr::null_mut();
        let handle = takumi_new(ptr::null(), 0, &mut err);
        assert!(handle.is_null());
        assert!(!err.is_null());
        let message = unsafe { CStr::from_ptr(err) }.to_str().unwrap().to_string();
        takumi_string_free(err);
        assert!(message.contains("fonts-dir"));
        assert_eq!(takumi_abi_version(), TAKUMI_ABI_VERSION);
    }
}
