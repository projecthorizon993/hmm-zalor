//! In-app document preview: extract readable text from office/PDF attachments.
//!
//! Session-only (no disk cache): the worker downloads bytes (bounded 10 MiB),
//! [`extract_text`] pulls plain/structured text, and the GUI keeps the result in RAM.

use std::io::{self, Cursor, Read, Write};

/// Max preview text kept in memory / shown in the full viewer.
pub const MAX_PREVIEW_CHARS: usize = 20_000;
/// Max visual pages rendered per document preview in RAM.
pub const MAX_PREVIEW_PAGES: usize = 8;
/// Max download size for a preview fetch (10 MiB).
pub const MAX_PREVIEW_BYTES: usize = 10 * 1024 * 1024;
const MAX_RENDERED_PAGE_PNG_BYTES: usize = 4 * 1024 * 1024;
const MAX_PREVIEW_ZIP_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PREVIEW_ZIP_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const PREVIEW_TOO_LARGE: &str = "File quá lớn để xem trước";
/// Max spreadsheet rows extracted per sheet.
const MAX_SHEET_ROWS: usize = 100;
/// Max spreadsheet columns extracted per row.
pub const MAX_SHEET_COLS: usize = 30;
/// Header marker wrapping each worksheet section inside extracted spreadsheet text.
const SHEET_HEADER_PREFIX: &str = "=== [Sheet: ";
const SHEET_HEADER_SUFFIX: &str = "] ===";

/// Parsed worksheet data rendered by the spreadsheet grid viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SheetPreview {
    pub name: String,
    pub rows: Vec<Vec<String>>,
}

/// Whether `ext` (without leading dot, case-insensitive) should render as a table grid.
pub fn is_spreadsheet_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "xls" | "xlsx" | "xlsm" | "xlsb" | "ods" | "csv" | "tsv"
    )
}

/// Extract readable text from raw file bytes by extension (no leading dot).
///
/// Supported extensions cover PDF, Office, spreadsheets, SVG/SVGZ, archives, code, and plain text.
pub fn is_previewable_ext(ext: &str) -> bool {
    matches!(
        ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str(),
        "pdf"
            | "doc"
            | "docx"
            | "odt"
            | "xls"
            | "xlsx"
            | "xlsm"
            | "xlsb"
            | "ods"
            | "ppt"
            | "pptx"
            | "odp"
            | "rtf"
            | "svg"
            | "svgz"
            | "zip"
            | "jar"
            | "apk"
            | "whl"
            | "epub"
            | "tar"
            | "tgz"
            | "gz"
            | "zst"
            | "tzst"
            | "txt"
            | "csv"
            | "tsv"
            | "md"
            | "log"
            | "json"
            | "xml"
            | "yaml"
            | "yml"
            | "ini"
            | "toml"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "rs"
            | "py"
            | "go"
            | "java"
            | "kt"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cs"
            | "php"
            | "rb"
            | "sh"
            | "bash"
            | "ps1"
            | "bat"
            | "cmd"
            | "sql"
            | "diff"
            | "patch"
            | "env"
            | "conf"
            | "cfg"
    )
}

/// Returns `true` for code/config/markup formats shown with monospace line numbers & syntax tinting.
pub fn is_code_ext(ext: &str) -> bool {
    matches!(
        ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str(),
        "json"
            | "xml"
            | "yaml"
            | "yml"
            | "ini"
            | "toml"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "rs"
            | "py"
            | "go"
            | "java"
            | "kt"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cs"
            | "php"
            | "rb"
            | "sh"
            | "bash"
            | "ps1"
            | "bat"
            | "cmd"
            | "sql"
            | "diff"
            | "patch"
            | "log"
            | "env"
            | "conf"
            | "cfg"
    )
}

/// Returns `true` for archive formats whose table of contents can be inspected in-app.
pub fn is_archive_ext(ext: &str) -> bool {
    matches!(
        ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str(),
        "zip" | "jar" | "apk" | "whl" | "epub" | "tar" | "tgz" | "gz" | "zst" | "tzst"
    )
}

pub fn extract_text(bytes: &[u8], ext: &str) -> Result<String, String> {
    extract_text_with_zip_budget(
        bytes,
        ext,
        ZipPreviewBudget {
            entry_limit: MAX_PREVIEW_ZIP_ENTRY_BYTES,
            remaining: MAX_PREVIEW_ZIP_TOTAL_BYTES,
        },
    )
}

fn extract_text_with_zip_budget(
    bytes: &[u8],
    ext: &str,
    mut budget: ZipPreviewBudget,
) -> Result<String, String> {
    let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let raw = match ext.as_str() {
        "pdf" => extract_pdf(bytes)?,
        "docx" => extract_docx(bytes, &mut budget)?,
        "doc" => extract_doc_ole(bytes)?,
        "xls" | "xlsx" | "xlsm" | "xlsb" | "ods" => extract_spreadsheet(bytes, &ext, budget)?,
        "pptx" => extract_pptx(bytes, &mut budget)?,
        "ppt" => extract_ppt_ole(bytes)?,
        "odt" | "odp" => extract_odf_xml(bytes, &mut budget)?,
        "svg" => decode_lossy(bytes),
        "svgz" => decompress_gz_preview(bytes)?,
        "zip" | "jar" | "apk" | "whl" | "epub" => extract_zip_listing(bytes)?,
        "tar" | "tgz" | "tzst" => extract_tar_listing(bytes, &ext)?,
        "gz" => decompress_gz_preview(bytes)?,
        "zst" => decompress_zst_preview(bytes)?,
        "json" => format_json_preview(bytes),
        "rtf" => strip_rtf(&decode_lossy(bytes)),
        e if is_previewable_ext(e) => decode_lossy(bytes),
        _ => return Err(format!("Không xem trước được .{ext}, hãy mở ngoài.")),
    };
    Ok(truncate_chars(&raw, MAX_PREVIEW_CHARS))
}

/// First `n` non-leading-blank lines of `text` for the inline bubble snippet.
pub fn snippet_lines(text: &str, n: usize) -> String {
    text.lines()
        .skip_while(|l| l.trim().is_empty())
        .take(n)
        .collect::<Vec<_>>()
        .join("\n")
}

struct TempPreviewDir(std::path::PathBuf);

impl TempPreviewDir {
    fn create() -> Option<Self> {
        let mut rand_bytes = [0u8; 8];
        getrandom::fill(&mut rand_bytes).ok()?;
        let mut suffix = String::with_capacity(16);
        for b in rand_bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut suffix, "{b:02x}");
        }
        let dir = std::env::temp_dir().join(format!("ctdozlite_docprev_{suffix}"));
        std::fs::create_dir_all(&dir).ok()?;
        Some(Self(dir))
    }
}

impl Drop for TempPreviewDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Render up to `max_pages` visual PNG previews in pure Rust (`hayro` for PDF, `resvg` for
/// SVG/SVGZ) with LibreOffice→`hayro` and OOXML embedded thumbnail fallbacks for Office files.
/// Returns an empty `Vec` when no visual renderer applies to `ext`.
pub fn render_visual_pages(bytes: &[u8], ext: &str, max_pages: usize) -> Vec<Vec<u8>> {
    let max_pages = max_pages.clamp(1, MAX_PREVIEW_PAGES);
    if bytes.is_empty() || bytes.len() > MAX_PREVIEW_BYTES {
        return Vec::new();
    }
    let ext_clean = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if ext_clean == "pdf" {
        return render_pdf_bytes_hayro(bytes, max_pages);
    }
    if ext_clean == "svg" || ext_clean == "svgz" {
        return render_svg_bytes_resvg(bytes).into_iter().collect();
    }
    if !matches!(
        ext_clean.as_str(),
        "doc" | "docx" | "ppt" | "pptx" | "odt" | "odp" | "rtf"
    ) {
        return Vec::new();
    }

    if let Some(tmp) = TempPreviewDir::create() {
        let input_path = tmp.0.join(format!("input.{ext_clean}"));
        if std::fs::write(&input_path, bytes).is_ok() {
            if let Some(pdf_path) = convert_office_to_pdf(&input_path, &tmp.0) {
                if let Ok(pdf_bytes) = std::fs::read(&pdf_path) {
                    let pages = render_pdf_bytes_hayro(&pdf_bytes, max_pages);
                    if !pages.is_empty() {
                        return pages;
                    }
                }
            }
            let thumb = render_platform_thumbnail(&input_path, &tmp.0);
            if !thumb.is_empty() {
                return thumb;
            }
        }
    }

    if matches!(ext_clean.as_str(), "docx" | "pptx" | "xlsx") {
        if let Some(thumb) = extract_ooxml_thumbnail(bytes) {
            return vec![thumb];
        }
    }

    Vec::new()
}

/// Pure-Rust PDF rasterizer using `hayro` (Apache-2.0/MIT): zero subprocesses, zero temp files,
/// bounded page resolution (`900px` target longest side) to keep RAM and CPU minimal.
fn render_pdf_bytes_hayro(pdf_bytes: &[u8], max_pages: usize) -> Vec<Vec<u8>> {
    use hayro::hayro_interpret::InterpreterSettings;
    use hayro::hayro_syntax::Pdf;
    use hayro::vello_cpu::color::palette::css::WHITE;
    use hayro::{PixmapSettings, RenderCache, RenderSettings};

    let Ok(pdf) = Pdf::new(pdf_bytes.to_vec()) else {
        return Vec::new();
    };
    let cache = RenderCache::new();
    let interpreter_settings = InterpreterSettings::default();
    let render_settings = RenderSettings::default();
    let mut out = Vec::new();
    for page in pdf.pages().iter().take(max_pages) {
        let (pw, ph) = page.render_dimensions();
        let longest = pw.max(ph).max(1.0);
        let scale = (900.0_f32 / longest).clamp(0.45, 2.0);
        let pixmap_settings = PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        };
        let rendered = hayro::render(
            page,
            &cache,
            &interpreter_settings,
            &render_settings,
            &pixmap_settings,
        );
        if let Ok(png) = rendered.into_png() {
            if !png.is_empty() && png.len() <= MAX_RENDERED_PAGE_PNG_BYTES {
                out.push(png);
            }
        }
    }
    out
}

/// Pure-Rust SVG / SVGZ rasterizer using `resvg` (no OS font scan for minimal RAM).
fn render_svg_bytes_resvg(svg_bytes: &[u8]) -> Option<Vec<u8>> {
    let opt = resvg::usvg::Options::default();
    let resolvers = resvg::usvg::Resolvers::default();
    let tree = resvg::usvg::Tree::from_data(svg_bytes, &opt, &resolvers).ok()?;
    let size = tree.size();
    let longest = size.width().max(size.height()).max(1.0);
    let scale = (900.0_f32 / longest).clamp(0.25, 4.0);
    let w = ((size.width() * scale).ceil() as u32).clamp(1, 1200);
    let h = ((size.height() * scale).ceil() as u32).clamp(1, 1200);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)?;
    pixmap.fill(resvg::tiny_skia::Color::WHITE);
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let png = pixmap.encode_png().ok()?;
    (!png.is_empty() && png.len() <= MAX_RENDERED_PAGE_PNG_BYTES).then_some(png)
}

fn format_json_preview(bytes: &[u8]) -> String {
    if bytes.len() <= 512 * 1024 {
        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) {
            if let Ok(pretty) = serde_json::to_string_pretty(&val) {
                return pretty;
            }
        }
    }
    decode_lossy(bytes)
}

fn format_bytes_short(n: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    if n >= MB {
        format!("{:.1} MB", n as f64 / MB as f64)
    } else if n >= KB {
        format!("{:.1} KB", n as f64 / KB as f64)
    } else {
        format!("{n} B")
    }
}

fn extract_zip_listing(bytes: &[u8]) -> Result<String, String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|_| "Không đọc được file nén ZIP".to_string())?;
    let total_entries = archive.len();
    let mut total_unpacked = 0u64;
    let mut total_packed = 0u64;
    let mut rows = Vec::with_capacity(total_entries.min(400));
    for i in 0..total_entries {
        if let Ok(entry) = archive.by_index(i) {
            let size = entry.size();
            let packed = entry.compressed_size();
            total_unpacked = total_unpacked.saturating_add(size);
            total_packed = total_packed.saturating_add(packed);
            if rows.len() < 400 {
                let kind = if entry.is_dir() { "DIR" } else { "FILE" };
                let name = entry.name().unwrap_or_default();
                rows.push(format!(
                    "{kind}\t{}\t{}\t{name}",
                    format_bytes_short(size),
                    format_bytes_short(packed),
                ));
            }
        }
    }
    let ratio = if total_unpacked > 0 {
        (100.0 - (total_packed as f64 * 100.0 / total_unpacked as f64)).clamp(0.0, 99.9)
    } else {
        0.0
    };
    let mut out = format!(
        "=== [Archive: {total_entries} mục · Gốc {} · Nén {} (giảm {:.0}%)] ===\n",
        format_bytes_short(total_unpacked),
        format_bytes_short(total_packed),
        ratio
    );
    for row in rows {
        out.push_str(&row);
        out.push('\n');
    }
    if total_entries > 400 {
        out.push_str(&format!("… và {} mục khác\n", total_entries - 400));
    }
    Ok(out)
}

fn extract_tar_listing(bytes: &[u8], ext: &str) -> Result<String, String> {
    let decoded_storage: Vec<u8>;
    let tar_bytes: &[u8] = if ext == "tgz" {
        let dec = flate2::read::GzDecoder::new(Cursor::new(bytes));
        let mut buf = Vec::new();
        dec.take(MAX_PREVIEW_ZIP_TOTAL_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|_| "Không giải nén được file .tgz".to_string())?;
        if buf.len() as u64 > MAX_PREVIEW_ZIP_TOTAL_BYTES {
            return Err(PREVIEW_TOO_LARGE.to_string());
        }
        decoded_storage = buf;
        &decoded_storage
    } else if ext == "tzst" {
        let dec = zstd::stream::Decoder::new(Cursor::new(bytes))
            .map_err(|_| "Không giải nén được file .tzst".to_string())?;
        let mut buf = Vec::new();
        dec.take(MAX_PREVIEW_ZIP_TOTAL_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|_| "Không giải nén được file .tzst".to_string())?;
        if buf.len() as u64 > MAX_PREVIEW_ZIP_TOTAL_BYTES {
            return Err(PREVIEW_TOO_LARGE.to_string());
        }
        decoded_storage = buf;
        &decoded_storage
    } else {
        bytes
    };
    let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
    let entries = archive
        .entries()
        .map_err(|_| "Không đọc được file nén TAR".to_string())?;
    let mut total_entries = 0usize;
    let mut total_unpacked = 0u64;
    let mut rows = Vec::new();
    for entry_res in entries {
        let Ok(entry) = entry_res else { break };
        total_entries += 1;
        let size = entry.size();
        total_unpacked = total_unpacked.saturating_add(size);
        if rows.len() < 400 {
            let kind = if entry.header().entry_type().is_dir() {
                "DIR"
            } else {
                "FILE"
            };
            let path = entry
                .path()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            rows.push(format!("{kind}\t{}\t-\t{path}", format_bytes_short(size)));
        }
    }
    let mut out = format!(
        "=== [Archive: {total_entries} mục · Tổng {}] ===\n",
        format_bytes_short(total_unpacked)
    );
    for row in rows {
        out.push_str(&row);
        out.push('\n');
    }
    if total_entries > 400 {
        out.push_str(&format!("… và {} mục khác\n", total_entries - 400));
    }
    Ok(out)
}

fn decompress_gz_preview(bytes: &[u8]) -> Result<String, String> {
    let cap = (MAX_PREVIEW_CHARS * 4) as u64;
    let dec = flate2::read::GzDecoder::new(Cursor::new(bytes));
    let mut buf = Vec::new();
    dec.take(cap)
        .read_to_end(&mut buf)
        .map_err(|_| "Không giải nén được file .gz".to_string())?;
    Ok(decode_lossy(&buf))
}

fn decompress_zst_preview(bytes: &[u8]) -> Result<String, String> {
    let cap = (MAX_PREVIEW_CHARS * 4) as u64;
    let dec = zstd::stream::Decoder::new(Cursor::new(bytes))
        .map_err(|_| "Không giải nén được file .zst".to_string())?;
    let mut buf = Vec::new();
    dec.take(cap)
        .read_to_end(&mut buf)
        .map_err(|_| "Không giải nén được file .zst".to_string())?;
    Ok(decode_lossy(&buf))
}

fn extract_odf_xml(bytes: &[u8], budget: &mut ZipPreviewBudget) -> Result<String, String> {
    let mut archive = open_office_zip(bytes)?;
    let xml = read_zip_entry(&mut archive, "content.xml", budget)?;
    let mut reader = quick_xml::Reader::from_str(&xml);
    reader.config_mut().trim_text(false);
    let mut out = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Text(t)) => {
                let s = text_content(&t);
                if !s.is_empty() {
                    out.push_str(&s);
                }
            }
            Ok(quick_xml::events::Event::End(e))
                if end_name_eq(&e, "p") || end_name_eq(&e, "h") =>
            {
                out.push('\n');
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

fn find_soffice_bin() -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    {
        for candidate in [
            r"C:\Program Files\LibreOffice\program\soffice.exe",
            r"C:\Program Files (x86)\LibreOffice\program\soffice.exe",
        ] {
            let p = std::path::Path::new(candidate);
            if p.is_file() {
                return p.to_path_buf();
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let p = std::path::Path::new("/Applications/LibreOffice.app/Contents/MacOS/soffice");
        if p.is_file() {
            return p.to_path_buf();
        }
    }
    std::path::PathBuf::from("soffice")
}

fn extract_ooxml_thumbnail(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    for candidate in [
        "docProps/thumbnail.png",
        "docProps/thumbnail.jpeg",
        "docProps/thumbnail.jpg",
    ] {
        if let Ok(entry) = archive.by_name(candidate) {
            if entry.size() == 0 || entry.size() > MAX_RENDERED_PAGE_PNG_BYTES as u64 {
                continue;
            }
            let mut buf = Vec::with_capacity(entry.size() as usize);
            if entry
                .take(MAX_RENDERED_PAGE_PNG_BYTES as u64 + 1)
                .read_to_end(&mut buf)
                .is_ok()
                && !buf.is_empty()
                && buf.len() <= MAX_RENDERED_PAGE_PNG_BYTES
            {
                return Some(buf);
            }
        }
    }
    None
}

fn convert_office_to_pdf(
    input: &std::path::Path,
    out_dir: &std::path::Path,
) -> Option<std::path::PathBuf> {
    let soffice = find_soffice_bin();
    let profile_dir = out_dir.join("lo_prof");
    let profile_url = format!(
        "file:///{}",
        profile_dir.to_string_lossy().replace('\\', "/")
    );
    let mut cmd = std::process::Command::new(soffice);
    cmd.arg(format!("-env:UserInstallation={profile_url}"))
        .args([
            "--headless",
            "--norestore",
            "--nolockcheck",
            "--convert-to",
            "pdf",
            "--outdir",
        ])
        .arg(out_dir)
        .arg(input)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    if !cmd.status().is_ok_and(|s| s.success()) {
        return None;
    }
    let candidate = out_dir.join("input.pdf");
    candidate.is_file().then_some(candidate)
}

// PDF rendering is handled directly in-process by pure-Rust `hayro` (`render_pdf_bytes_hayro`).

#[cfg(target_os = "macos")]
fn render_platform_thumbnail(
    input_path: &std::path::Path,
    out_dir: &std::path::Path,
) -> Vec<Vec<u8>> {
    let ok = std::process::Command::new("qlmanage")
        .args(["-t", "-s", "1100", "-o"])
        .arg(out_dir)
        .arg(input_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return Vec::new();
    }
    let Some(name) = input_path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let candidate = out_dir.join(format!("{name}.png"));
    std::fs::read(candidate)
        .ok()
        .filter(|b| !b.is_empty() && b.len() <= MAX_RENDERED_PAGE_PNG_BYTES)
        .map(|b| vec![b])
        .unwrap_or_default()
}

#[cfg(not(target_os = "macos"))]
fn render_platform_thumbnail(
    _input_path: &std::path::Path,
    _out_dir: &std::path::Path,
) -> Vec<Vec<u8>> {
    Vec::new()
}

/// Parse extracted workbook / CSV / TSV preview text into per-sheet rows.
pub fn parse_sheets_from_text(text: &str, ext: &str) -> Vec<SheetPreview> {
    let ext = ext.to_ascii_lowercase();
    if ext == "csv" || ext == "tsv" {
        let delim = if ext == "tsv" { '\t' } else { ',' };
        let rows: Vec<Vec<String>> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .take(MAX_SHEET_ROWS)
            .map(|l| split_delimited_line(l, delim))
            .collect();
        return vec![SheetPreview {
            name: ext.to_ascii_uppercase(),
            rows,
        }];
    }

    let mut sheets: Vec<SheetPreview> = Vec::new();
    let mut current: Option<SheetPreview> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(SHEET_HEADER_PREFIX) {
            if let Some(name) = rest.strip_suffix(SHEET_HEADER_SUFFIX) {
                if let Some(prev) = current.take() {
                    if !prev.rows.is_empty() {
                        sheets.push(prev);
                    }
                }
                current = Some(SheetPreview {
                    name: name.to_string(),
                    rows: Vec::new(),
                });
                continue;
            }
        }
        if line.trim().is_empty() {
            continue;
        }
        let target = current.get_or_insert_with(|| SheetPreview {
            name: "Sheet1".to_string(),
            rows: Vec::new(),
        });
        target
            .rows
            .push(line.split('\t').map(str::to_string).collect());
    }
    if let Some(last) = current {
        if !last.rows.is_empty() {
            sheets.push(last);
        }
    }
    sheets
}

fn split_delimited_line(line: &str, delim: char) -> Vec<String> {
    if delim == '\t' {
        return line.split('\t').map(str::to_string).collect();
    }
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                if in_quotes && chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    in_quotes = !in_quotes;
                }
            }
            c if c == delim && !in_quotes => {
                cells.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

fn decode_lossy(bytes: &[u8]) -> String {
    // Strip UTF-8 BOM if present, then lossy-decode.
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max).collect();
    format!("{head}…")
}

fn extract_pdf(bytes: &[u8]) -> Result<String, String> {
    pdf_extract::extract_text_from_mem(bytes).map_err(|e| format!("Không đọc được PDF: {e}"))
}

#[derive(Clone, Copy)]
struct ZipPreviewBudget {
    entry_limit: u64,
    remaining: u64,
}

impl ZipPreviewBudget {
    fn copy_entry(
        &mut self,
        input: impl Read,
        declared_size: u64,
        name: &str,
        output: &mut impl Write,
    ) -> Result<(), String> {
        let limit = self.entry_limit.min(self.remaining);
        if declared_size > limit {
            return Err(PREVIEW_TOO_LARGE.to_string());
        }

        let read_size = io::copy(&mut input.take(limit + 1), output)
            .map_err(|e| format!("Không đọc được {name}: {e}"))?;
        if read_size > limit {
            return Err(PREVIEW_TOO_LARGE.to_string());
        }
        self.remaining -= declared_size.max(read_size);
        Ok(())
    }
}

type OfficeZip<'a> = zip::ZipArchive<Cursor<&'a [u8]>>;

fn open_office_zip(bytes: &[u8]) -> Result<OfficeZip<'_>, String> {
    zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("Không mở được file Office: {e}"))
}

fn read_zip_entry(
    archive: &mut OfficeZip<'_>,
    name: &str,
    budget: &mut ZipPreviewBudget,
) -> Result<String, String> {
    let file = archive
        .by_name(name)
        .map_err(|_| format!("Thiếu {name} trong file Office."))?;
    let declared_size = file.size();
    let mut bytes = Vec::new();
    budget.copy_entry(file, declared_size, name, &mut bytes)?;
    String::from_utf8(bytes).map_err(|e| format!("Không đọc được {name}: {e}"))
}

fn local_name_eq(e: &quick_xml::events::BytesStart<'_>, tag: &str) -> bool {
    e.local_name().into_inner() == tag
}

fn end_name_eq(e: &quick_xml::events::BytesEnd<'_>, tag: &str) -> bool {
    e.local_name().into_inner() == tag
}

/// Decoded text content of a `BytesText` event (entity-unescaped).
fn text_content(e: &quick_xml::events::BytesText<'_>) -> String {
    quick_xml::escape::unescape(&e.xml10_content())
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| e.xml10_content().into_owned())
}

/// Normalize blank lines (at most 1 consecutive empty line) and trim outer whitespace.
fn normalize_multiline(s: &str) -> String {
    let mut collapsed = String::with_capacity(s.len());
    let mut blank_run = 0;
    for line in s.split('\n') {
        let t = line.trim_end();
        if t.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !collapsed.is_empty() {
                collapsed.push('\n');
            }
        } else {
            blank_run = 0;
            collapsed.push_str(t);
            collapsed.push('\n');
        }
    }
    collapsed.trim().to_string()
}

/// Extract structured paragraphs, breaks, tabs, and table rows from Word/slide XML.
fn collect_structured_xml_text(xml: &str) -> String {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut out = String::new();
    let mut in_t = false;
    let mut in_tc = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if local_name_eq(&e, "t") {
                    in_t = true;
                } else if local_name_eq(&e, "tc") {
                    in_tc = true;
                } else if local_name_eq(&e, "tab") {
                    out.push('\t');
                } else if local_name_eq(&e, "br") || local_name_eq(&e, "cr") {
                    out.push('\n');
                }
            }
            Ok(Event::Empty(e)) => {
                if local_name_eq(&e, "tab") {
                    out.push('\t');
                } else if local_name_eq(&e, "br") || local_name_eq(&e, "cr") {
                    out.push('\n');
                }
            }
            Ok(Event::Text(e)) => {
                if in_t {
                    out.push_str(&text_content(&e));
                }
            }
            Ok(Event::End(e)) => {
                if end_name_eq(&e, "t") {
                    in_t = false;
                } else if end_name_eq(&e, "tc") {
                    in_tc = false;
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    if !out.ends_with('\t') && !out.ends_with('\n') {
                        out.push('\t');
                    }
                } else if end_name_eq(&e, "tr") {
                    while out.ends_with('\t') {
                        out.pop();
                    }
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                } else if end_name_eq(&e, "p") {
                    if in_tc {
                        if !out.ends_with(' ') && !out.ends_with('\t') && !out.ends_with('\n') {
                            out.push(' ');
                        }
                    } else if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    normalize_multiline(&out)
}

fn extract_docx(bytes: &[u8], budget: &mut ZipPreviewBudget) -> Result<String, String> {
    let mut archive = open_office_zip(bytes)?;
    let xml = read_zip_entry(&mut archive, "word/document.xml", budget)?;
    Ok(collect_structured_xml_text(&xml))
}

/// Parse `xl/sharedStrings.xml` into an ordered list of strings.
fn parse_shared_strings(xml: &str) -> Vec<String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_si = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if local_name_eq(&e, "si") {
                    in_si = true;
                    current.clear();
                }
            }
            Ok(Event::Text(e)) => {
                if in_si {
                    current.push_str(&text_content(&e));
                }
            }
            Ok(Event::End(e)) => {
                if end_name_eq(&e, "si") {
                    in_si = false;
                    out.push(std::mem::take(&mut current));
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

/// Render one worksheet XML as tab-separated rows (capped at [`MAX_SHEET_ROWS`]).
fn render_sheet(xml: &str, shared: &[String]) -> Vec<String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut rows: Vec<String> = Vec::new();
    let mut cells: Vec<String> = Vec::new();
    let flush_row = |cells: &mut Vec<String>, rows: &mut Vec<String>| {
        if !cells.iter().all(|c| c.trim().is_empty()) {
            rows.push(cells.join("\t"));
        }
        cells.clear();
    };
    let mut in_value = false;
    let mut cell_is_shared = false;
    let mut value = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if local_name_eq(&e, "row") {
                    if rows.len() >= MAX_SHEET_ROWS {
                        break;
                    }
                    if !cells.is_empty() {
                        flush_row(&mut cells, &mut rows);
                    }
                } else if local_name_eq(&e, "c") {
                    cell_is_shared = e.attributes().filter_map(|a| a.ok()).any(|a| {
                        a.key.as_ref() == "t" && a.value.as_ref() == "s"
                    });
                    value.clear();
                } else if local_name_eq(&e, "v") || local_name_eq(&e, "t") {
                    in_value = true;
                }
            }
            Ok(Event::Text(e)) => {
                if in_value {
                    value.push_str(&text_content(&e));
                }
            }
            Ok(Event::End(e)) => {
                if end_name_eq(&e, "v") || end_name_eq(&e, "t") {
                    in_value = false;
                } else if end_name_eq(&e, "c") {
                    let text = if cell_is_shared {
                        value
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| shared.get(i))
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        value.clone()
                    };
                    cells.push(text);
                    cell_is_shared = false;
                    value.clear();
                } else if end_name_eq(&e, "row") {
                    flush_row(&mut cells, &mut rows);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    if !cells.is_empty() && rows.len() < MAX_SHEET_ROWS {
        flush_row(&mut cells, &mut rows);
    }
    rows
}

fn list_zip_names(archive: &OfficeZip<'_>) -> Vec<String> {
    archive
        .file_names()
        .filter_map(Result::ok)
        .map(|name| name.into_owned())
        .collect()
}

fn format_calamine_cell(cell: &calamine::Data) -> String {
    use calamine::Data;
    match cell {
        Data::Empty => String::new(),
        Data::String(s) => s.replace(['\t', '\r', '\n'], " "),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => {
            if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{f:.0}")
            } else {
                format!("{f}")
            }
        }
        Data::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        Data::DateTime(dt) => {
            let (y, m, d, hh, mm, ss, _) = dt.to_ymd_hms_milli();
            if y == 1899 && m == 12 && d == 31 {
                format!("{hh:02}:{mm:02}:{ss:02}")
            } else if hh == 0 && mm == 0 && ss == 0 {
                format!("{y:04}-{m:02}-{d:02}")
            } else {
                format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
            }
        }
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(e) => format!("{e}"),
    }
}

fn render_calamine_workbook<'a, R>(wb: &mut R) -> Result<String, String>
where
    R: calamine::Reader<Cursor<&'a [u8]>>,
{
    let names = wb.sheet_names();
    if names.is_empty() {
        return Err("Không tìm thấy sheet nào trong file bảng tính.".to_string());
    }
    let mut sections = Vec::new();
    for name in names {
        let Ok(range) = wb.worksheet_range(&name) else {
            continue;
        };
        let mut sheet_rows = Vec::new();
        for row in range.rows() {
            if sheet_rows.len() >= MAX_SHEET_ROWS {
                break;
            }
            let mut cells: Vec<String> = row
                .iter()
                .take(MAX_SHEET_COLS)
                .map(format_calamine_cell)
                .collect();
            while cells.last().is_some_and(|c| c.trim().is_empty()) {
                cells.pop();
            }
            if !cells.is_empty() {
                sheet_rows.push(cells.join("\t"));
            }
        }
        if !sheet_rows.is_empty() {
            sections.push(format!(
                "{SHEET_HEADER_PREFIX}{name}{SHEET_HEADER_SUFFIX}\n{}",
                sheet_rows.join("\n")
            ));
        }
    }
    if sections.is_empty() {
        return Err("File bảng tính không có dữ liệu text.".to_string());
    }
    Ok(sections.join("\n\n"))
}

fn check_spreadsheet_zip(bytes: &[u8], mut budget: ZipPreviewBudget) -> Result<(), String> {
    let Ok(mut archive) = zip::ZipArchive::new(Cursor::new(bytes)) else {
        return Ok(());
    };
    let mut sink = io::sink();
    for index in 0..archive.len() {
        let file = archive.by_index(index).map_err(|e| {
            format!(
                "Không đọc được mục ZIP {} trong file bảng tính: {e}",
                index + 1
            )
        })?;
        let name = file
            .name()
            .map_err(|e| format!("Không đọc được tên mục ZIP trong file bảng tính: {e}"))?
            .into_owned();
        let declared_size = file.size();
        budget.copy_entry(file, declared_size, &name, &mut sink)?;
    }
    Ok(())
}

fn extract_spreadsheet(
    bytes: &[u8],
    ext: &str,
    mut budget: ZipPreviewBudget,
) -> Result<String, String> {
    use calamine::{open_workbook_auto_from_rs, open_workbook_from_rs, Ods, Xls, Xlsb, Xlsx};

    // Format detection can try ZIP readers even when the extension is .xls.
    check_spreadsheet_zip(bytes, budget)?;
    let res = match ext {
        "xls" => open_workbook_from_rs::<Xls<_>, _>(Cursor::new(bytes))
            .map_err(|e| e.to_string())
            .and_then(|mut w| render_calamine_workbook(&mut w)),
        "xlsb" => open_workbook_from_rs::<Xlsb<_>, _>(Cursor::new(bytes))
            .map_err(|e| e.to_string())
            .and_then(|mut w| render_calamine_workbook(&mut w)),
        "ods" => open_workbook_from_rs::<Ods<_>, _>(Cursor::new(bytes))
            .map_err(|e| e.to_string())
            .and_then(|mut w| render_calamine_workbook(&mut w)),
        _ => open_workbook_from_rs::<Xlsx<_>, _>(Cursor::new(bytes))
            .map_err(|e| e.to_string())
            .and_then(|mut w| render_calamine_workbook(&mut w)),
    };
    if res.is_ok() {
        return res;
    }
    if let Ok(mut auto) = open_workbook_auto_from_rs(Cursor::new(bytes)) {
        if let Ok(text) = render_calamine_workbook(&mut auto) {
            return Ok(text);
        }
    }
    if matches!(ext, "xlsx" | "xlsm") {
        if let Ok(text) = extract_xlsx_raw_xml(bytes, &mut budget) {
            return Ok(text);
        }
    }
    res.map_err(|e| format!("Không đọc được bảng tính (.{ext}): {e}"))
}

fn extract_xlsx_raw_xml(bytes: &[u8], budget: &mut ZipPreviewBudget) -> Result<String, String> {
    let mut archive = open_office_zip(bytes)?;
    let names = list_zip_names(&archive);
    let shared = names
        .iter()
        .any(|n| n == "xl/sharedStrings.xml")
        .then(|| {
            read_zip_entry(&mut archive, "xl/sharedStrings.xml", budget)
                .map(|xml| parse_shared_strings(&xml))
        })
        .transpose()?
        .unwrap_or_default();
    let mut sheets: Vec<String> = names
        .iter()
        .filter(|n| n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml"))
        .cloned()
        .collect();
    sheets.sort_by_key(|s| natural_num_key(s));
    if sheets.is_empty() {
        return Err("Không tìm thấy sheet nào trong file Excel.".to_string());
    }
    let mut sections = Vec::new();
    for (idx, sheet_path) in sheets.iter().enumerate() {
        let xml = read_zip_entry(&mut archive, sheet_path, budget)?;
        let rows = render_sheet(&xml, &shared);
        if rows.is_empty() {
            continue;
        }
        sections.push(format!(
            "{SHEET_HEADER_PREFIX}Sheet{}{SHEET_HEADER_SUFFIX}\n{}",
            idx + 1,
            rows.join("\n")
        ));
    }
    if sections.is_empty() {
        return Err("File Excel không có dữ liệu text.".to_string());
    }
    Ok(sections.join("\n\n"))
}

fn natural_num_key(path: &str) -> (u32, String) {
    let digits: String = path.chars().filter(|c| c.is_ascii_digit()).collect();
    let num = digits.parse::<u32>().unwrap_or(u32::MAX);
    (num, path.to_string())
}

fn extract_pptx(bytes: &[u8], budget: &mut ZipPreviewBudget) -> Result<String, String> {
    let mut archive = open_office_zip(bytes)?;
    let names = list_zip_names(&archive);
    let mut slides: Vec<String> = names
        .iter()
        .filter(|n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml"))
        .cloned()
        .collect();
    slides.sort_by_key(|s| natural_num_key(s));
    if slides.is_empty() {
        return Err("Không tìm thấy slide nào trong file PowerPoint.".to_string());
    }
    let mut out = Vec::new();
    for (idx, slide_name) in slides.iter().enumerate() {
        let xml = read_zip_entry(&mut archive, slide_name, budget)?;
        let text = collect_structured_xml_text(&xml);
        if !text.trim().is_empty() {
            out.push(format!("--- Slide {} ---\n{}", idx + 1, text));
        }
    }
    if out.is_empty() {
        return Err("File PowerPoint không có dữ liệu text.".to_string());
    }
    Ok(out.join("\n\n"))
}

fn read_cfb_stream<R: std::io::Read + std::io::Seek>(
    comp: &mut cfb::CompoundFile<R>,
    name: &str,
) -> Option<Vec<u8>> {
    let mut stream = comp.open_stream(name).ok()?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn read_u16_le(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_i16_le(b: &[u8], off: usize) -> Option<i16> {
    let s = b.get(off..off + 2)?;
    Some(i16::from_le_bytes([s[0], s[1]]))
}

fn read_u32_le(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_i32_le(b: &[u8], off: usize) -> Option<i32> {
    let s = b.get(off..off + 4)?;
    Some(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Decode single-byte Windows-1252 buffer into UTF-8.
fn decode_cp1252(bytes: &[u8]) -> String {
    const MAP_80_9F: [char; 32] = [
        '€', '\u{0081}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{008D}',
        'Ž', '\u{008F}', '\u{0090}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›',
        'œ', '\u{009D}', 'ž', 'Ÿ',
    ];
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let ch = match b {
            0x80..=0x9F => MAP_80_9F[(b - 0x80) as usize],
            _ => char::from(b),
        };
        out.push(ch);
    }
    out
}

fn decode_utf16_le(bytes: &[u8]) -> String {
    let units = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]));
    char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Strip Word binary field codes/control characters and normalize line/cell breaks.
fn clean_word_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut field_depth: usize = 0;
    let mut in_field_code = false;
    for ch in raw.chars() {
        match ch {
            '\u{0013}' => {
                field_depth += 1;
                in_field_code = true;
            }
            '\u{0014}' => {
                in_field_code = false;
            }
            '\u{0015}' => {
                field_depth = field_depth.saturating_sub(1);
                if field_depth == 0 {
                    in_field_code = false;
                }
            }
            _ if in_field_code => {}
            '\r' | '\u{000B}' | '\u{000C}' => out.push('\n'),
            '\u{0007}' => out.push('\t'),
            '\n' | '\t' => out.push(ch),
            c if c < ' ' => {}
            c => out.push(c),
        }
    }
    normalize_multiline(&out)
}

fn parse_doc_piece_table<R: std::io::Read + std::io::Seek>(
    comp: &mut cfb::CompoundFile<R>,
    word: &[u8],
) -> Option<String> {
    if word.len() < 0x44 {
        return None;
    }
    let flags = read_u16_le(word, 0x0A)?;
    let mut pos = 0x20usize;
    let csw = read_u16_le(word, pos)? as usize;
    pos = pos.checked_add(2 + csw * 2)?;
    let cslw = read_u16_le(word, pos)? as usize;
    let rg_lw_pos = pos + 2;
    let ccp_text = if cslw >= 4 {
        read_i32_le(word, rg_lw_pos + 12).map(|v| v.max(0) as u32).unwrap_or(0)
    } else {
        0
    };
    pos = rg_lw_pos.checked_add(cslw * 4)?;
    let cb_rg_fc_lcb = read_u16_le(word, pos)? as usize;
    if cb_rg_fc_lcb <= 33 {
        return None;
    }
    let fc_clx_pos = pos + 2 + 33 * 8;
    let fc_clx = read_u32_le(word, fc_clx_pos)? as usize;
    let lcb_clx = read_u32_le(word, fc_clx_pos + 4)? as usize;
    if lcb_clx == 0 {
        return None;
    }
    let table_name = if (flags & 0x0200) != 0 { "/1Table" } else { "/0Table" };
    let table = read_cfb_stream(comp, table_name)?;
    let clx = table.get(fc_clx..fc_clx.checked_add(lcb_clx)?)?;

    let mut i = 0usize;
    let pcd_slice = loop {
        let clxt = *clx.get(i)?;
        if clxt == 0x01 {
            let cb = read_i16_le(clx, i + 1)?;
            if cb < 0 {
                return None;
            }
            i = i.checked_add(3 + cb as usize)?;
        } else if clxt == 0x02 {
            let lcb_pcd = read_u32_le(clx, i + 1)? as usize;
            break clx.get(i + 5..i + 5 + lcb_pcd)?;
        } else {
            return None;
        }
    };
    if pcd_slice.len() < 16 {
        return None;
    }
    let n = (pcd_slice.len() - 4) / 12;
    let pcd_base = (n + 1) * 4;
    if pcd_base + n * 8 > pcd_slice.len() {
        return None;
    }
    let mut raw = String::new();
    for k in 0..n {
        let cp0 = read_u32_le(pcd_slice, k * 4)?;
        let cp1 = read_u32_le(pcd_slice, (k + 1) * 4)?;
        if ccp_text > 0 && cp0 >= ccp_text {
            break;
        }
        let mut char_count = cp1.saturating_sub(cp0);
        if ccp_text > 0 {
            char_count = char_count.min(ccp_text - cp0);
        }
        let fc_raw = read_u32_le(pcd_slice, pcd_base + k * 8 + 2)?;
        if (fc_raw & 0x4000_0000) != 0 {
            let byte_off = ((fc_raw & 0x3FFF_FFFF) / 2) as usize;
            let len = char_count as usize;
            if let Some(chunk) = word.get(byte_off..byte_off.saturating_add(len)) {
                raw.push_str(&decode_cp1252(chunk));
            }
        } else {
            let byte_off = (fc_raw & 0x3FFF_FFFF) as usize;
            let len = (char_count as usize).saturating_mul(2);
            if let Some(chunk) = word.get(byte_off..byte_off.saturating_add(len)) {
                raw.push_str(&decode_utf16_le(chunk));
            }
        }
    }
    let cleaned = clean_word_text(&raw);
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Fallback printable-text scan inside an OLE binary stream (UTF-16LE + UTF-8/ASCII runs).
fn extract_ole_readable_text(data: &[u8]) -> String {
    let mut chunks = Vec::new();
    let mut cur_utf16 = Vec::new();
    let mut i = 0usize;
    while i + 1 < data.len() {
        let code = u16::from_le_bytes([data[i], data[i + 1]]);
        let ch_opt = char::from_u32(code as u32);
        let is_readable = ch_opt.is_some_and(|c| {
            c.is_alphanumeric()
                || matches!(c, ' ' | '\t' | '\n' | '\r' | '.' | ',' | ':' | ';' | '-' | '/' | '(' | ')' | '%' | '!' | '?')
        });
        if is_readable && code >= 0x20 || matches!(code, 0x0D | 0x0A | 0x09) {
            cur_utf16.push(code);
            i += 2;
        } else {
            if cur_utf16.len() >= 6 {
                let s = String::from_utf16_lossy(&cur_utf16).replace('\r', "\n");
                if s.chars().any(|c| c.is_alphabetic()) {
                    chunks.push(s.trim().to_string());
                }
            }
            cur_utf16.clear();
            i += 2;
        }
    }
    if cur_utf16.len() >= 6 {
        let s = String::from_utf16_lossy(&cur_utf16).replace('\r', "\n");
        if s.chars().any(|c| c.is_alphabetic()) {
            chunks.push(s.trim().to_string());
        }
    }
    if !chunks.is_empty() {
        return normalize_multiline(&chunks.join("\n"));
    }

    // ASCII / CP1252 printable fallback.
    let mut cur_ascii = Vec::new();
    for &b in data {
        if matches!(b, 0x20..=0x7E | b'\r' | b'\n' | b'\t') {
            cur_ascii.push(b);
        } else {
            if cur_ascii.len() >= 8 {
                let s = String::from_utf8_lossy(&cur_ascii).replace('\r', "\n");
                if s.chars().filter(|c| c.is_alphabetic()).count() >= 4 {
                    chunks.push(s.trim().to_string());
                }
            }
            cur_ascii.clear();
        }
    }
    if cur_ascii.len() >= 8 {
        let s = String::from_utf8_lossy(&cur_ascii).replace('\r', "\n");
        if s.chars().filter(|c| c.is_alphabetic()).count() >= 4 {
            chunks.push(s.trim().to_string());
        }
    }
    normalize_multiline(&chunks.join("\n"))
}

fn extract_doc_ole(bytes: &[u8]) -> Result<String, String> {
    let mut comp = cfb::CompoundFile::open(Cursor::new(bytes))
        .map_err(|e| format!("Không mở được file Word (.doc): {e}"))?;
    let word = read_cfb_stream(&mut comp, "/WordDocument")
        .ok_or_else(|| "Thiếu dữ liệu WordDocument trong file .doc.".to_string())?;
    if let Some(text) = parse_doc_piece_table(&mut comp, &word) {
        return Ok(text);
    }
    let fallback = extract_ole_readable_text(&word);
    if fallback.trim().is_empty() {
        return Err("File Word (.doc) không có dữ liệu text đọc được.".to_string());
    }
    Ok(fallback)
}

fn walk_ppt_records(
    slice: &[u8],
    in_slide: bool,
    current_slide: &mut Vec<String>,
    slides: &mut Vec<Vec<String>>,
    loose_atoms: &mut Vec<String>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    let mut pos = 0usize;
    while pos + 8 <= slice.len() {
        let ver_inst = u16::from_le_bytes([slice[pos], slice[pos + 1]]);
        let rec_type = u16::from_le_bytes([slice[pos + 2], slice[pos + 3]]);
        let rec_len = u32::from_le_bytes([
            slice[pos + 4],
            slice[pos + 5],
            slice[pos + 6],
            slice[pos + 7],
        ]) as usize;
        pos += 8;
        let Some(end) = pos.checked_add(rec_len).filter(|&e| e <= slice.len()) else {
            break;
        };
        let payload = &slice[pos..end];
        let rec_ver = ver_inst & 0x0F;
        if rec_ver == 0x0F {
            // Skip MainMaster (0x03F0) boilerplate like "Click to edit Master title style".
            if rec_type == 0x03F0 {
                pos = end;
                continue;
            }
            if rec_type == 0x03EE {
                let mut slide_lines = Vec::new();
                walk_ppt_records(payload, true, &mut slide_lines, slides, loose_atoms, depth + 1);
                if !slide_lines.is_empty() {
                    slides.push(slide_lines);
                }
            } else {
                walk_ppt_records(payload, in_slide, current_slide, slides, loose_atoms, depth + 1);
            }
        } else if rec_type == 0x0FA0 {
            let text = normalize_multiline(&decode_utf16_le(payload).replace('\r', "\n"));
            if !text.is_empty() {
                if in_slide {
                    current_slide.push(text);
                } else {
                    loose_atoms.push(text);
                }
            }
        } else if rec_type == 0x0FA8 {
            let text = normalize_multiline(&decode_cp1252(payload).replace('\r', "\n"));
            if !text.is_empty() {
                if in_slide {
                    current_slide.push(text);
                } else {
                    loose_atoms.push(text);
                }
            }
        }
        pos = end;
    }
}

fn extract_ppt_ole(bytes: &[u8]) -> Result<String, String> {
    let mut comp = cfb::CompoundFile::open(Cursor::new(bytes))
        .map_err(|e| format!("Không mở được file PowerPoint (.ppt): {e}"))?;
    let ppt = read_cfb_stream(&mut comp, "/PowerPoint Document")
        .ok_or_else(|| "Thiếu dữ liệu PowerPoint Document trong file .ppt.".to_string())?;
    let mut slides: Vec<Vec<String>> = Vec::new();
    let mut scratch = Vec::new();
    let mut loose_atoms = Vec::new();
    walk_ppt_records(&ppt, false, &mut scratch, &mut slides, &mut loose_atoms, 0);
    if !slides.is_empty() {
        let rendered: Vec<String> = slides
            .into_iter()
            .enumerate()
            .map(|(i, lines)| format!("--- Slide {} ---\n{}", i + 1, lines.join("\n")))
            .collect();
        return Ok(rendered.join("\n\n"));
    }
    if !loose_atoms.is_empty() {
        return Ok(loose_atoms.join("\n\n"));
    }
    let fallback = extract_ole_readable_text(&ppt);
    if fallback.trim().is_empty() {
        return Err("File PowerPoint (.ppt) không có dữ liệu text đọc được.".to_string());
    }
    Ok(fallback)
}

/// Best-effort RTF strip: drop `\controlword`, keep grouped text.
fn strip_rtf(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' | '}' => {}
            '\\' => {
                // Control word: letters, optional numeric param, optional trailing space.
                let mut word = String::new();
                while let Some(&nc) = chars.peek() {
                    if nc.is_ascii_alphabetic() {
                        word.push(nc);
                        chars.next();
                    } else {
                        break;
                    }
                }
                while let Some(&nc) = chars.peek() {
                    if nc.is_ascii_digit() || nc == '-' {
                        chars.next();
                    } else {
                        break;
                    }
                }
                if matches!(word.as_str(), "par" | "line" | "tab") {
                    out.push(if word == "tab" { '\t' } else { '\n' });
                } else if word.is_empty() {
                    // Escaped literal char (e.g. \\ \{ \}).
                    if let Some(nc) = chars.next() {
                        if nc != ' ' {
                            out.push(nc);
                        }
                    }
                } else if chars.peek() == Some(&' ') {
                    chars.next();
                }
            }
            _ => out.push(c),
        }
    }
    // Collapse 3+ newlines left by stripped groups.
    let mut collapsed = String::with_capacity(out.len());
    let mut blank_run = 0;
    for line in out.split('\n') {
        let t = line.trim();
        if t.is_empty() {
            blank_run += 1;
            if blank_run <= 1 {
                collapsed.push('\n');
            }
        } else {
            blank_run = 0;
            collapsed.push_str(t);
            collapsed.push('\n');
        }
    }
    collapsed.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const TOO_LARGE: &str = "File quá lớn để xem trước";
    const WORD_XML: &[u8] = b"<document><p><t>Hello</t></p></document>";
    const SLIDE_XML: &[u8] = b"<slide><p><t>Hello</t></p></slide>";

    fn zip_fixture(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, contents) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn preview_with_limits(
        bytes: &[u8],
        ext: &str,
        entry_limit: u64,
        total_limit: u64,
    ) -> Result<String, String> {
        extract_text_with_zip_budget(
            bytes,
            ext,
            ZipPreviewBudget {
                entry_limit,
                remaining: total_limit,
            },
        )
    }

    #[test]
    fn docx_preview_accepts_entry_at_limit() {
        let file = zip_fixture(&[("word/document.xml", WORD_XML)]);
        let size = WORD_XML.len() as u64;
        assert_eq!(
            preview_with_limits(&file, "docx", size, size).unwrap(),
            "Hello"
        );
    }

    #[test]
    fn docx_preview_rejects_entry_one_byte_over_limit() {
        let file = zip_fixture(&[("word/document.xml", WORD_XML)]);
        let size = WORD_XML.len() as u64;
        assert_eq!(
            preview_with_limits(&file, "docx", size - 1, size).unwrap_err(),
            TOO_LARGE
        );
    }

    #[test]
    fn pptx_preview_rejects_slides_over_total_limit() {
        let file = zip_fixture(&[
            ("ppt/slides/slide1.xml", SLIDE_XML),
            ("ppt/slides/slide2.xml", SLIDE_XML),
        ]);
        let size = SLIDE_XML.len() as u64;
        assert_eq!(
            preview_with_limits(&file, "pptx", size, 2 * size).unwrap(),
            "--- Slide 1 ---\nHello\n\n--- Slide 2 ---\nHello"
        );
        assert_eq!(
            preview_with_limits(&file, "pptx", size, 2 * size - 1).unwrap_err(),
            TOO_LARGE
        );
    }

    #[test]
    fn spreadsheet_preview_rejects_zip_over_total_limit_for_all_spreadsheet_extensions() {
        let file = zip_fixture(&[("one.xml", b"hello"), ("two.xml", b"world")]);
        for ext in ["xlsx", "xlsm", "xlsb", "ods", "XLS"] {
            assert_eq!(
                preview_with_limits(&file, ext, 5, 9).unwrap_err(),
                TOO_LARGE,
                "{ext}"
            );
        }
    }

    #[test]
    fn spreadsheet_preview_rejects_corrupt_entry_during_preflight() {
        let mut file = zip_fixture(&[("unused.xml", b"preview payload")]);
        let start = file
            .windows(b"preview payload".len())
            .position(|window| window == b"preview payload")
            .unwrap();
        file[start] ^= 1;

        let error = preview_with_limits(&file, "xlsx", 128, 256).unwrap_err();
        assert!(error.starts_with("Không đọc được unused.xml"), "{error}");
    }

    #[test]
    fn xlsx_preview_reads_named_sheet_through_calamine() {
        let file = zip_fixture(&[
            (
                "_rels/.rels",
                br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Example" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Hello</t></is></c></row></sheetData></worksheet>"#,
            ),
        ]);

        assert_eq!(
            extract_text(&file, "xlsx").unwrap(),
            "=== [Sheet: Example] ===\nHello"
        );
    }

    #[test]
    fn docx_preview_stops_reading_at_one_byte_over_limit() {
        let mut budget = ZipPreviewBudget {
            entry_limit: 3,
            remaining: 8,
        };
        let mut input = Cursor::new(b"abcde");
        assert_eq!(
            budget
                .copy_entry(&mut input, 2, "example", &mut io::sink())
                .unwrap_err(),
            TOO_LARGE
        );
        assert_eq!(input.position(), 4);
    }

    #[test]
    fn docx_preview_charges_larger_declared_size_to_total() {
        let mut budget = ZipPreviewBudget {
            entry_limit: 4,
            remaining: 4,
        };
        budget
            .copy_entry(&b"a"[..], 3, "first", &mut io::sink())
            .unwrap();

        let mut input = Cursor::new(b"bc");
        assert_eq!(
            budget
                .copy_entry(&mut input, 2, "second", &mut io::sink())
                .unwrap_err(),
            TOO_LARGE
        );
        assert_eq!(input.position(), 0);
    }

    #[test]
    fn xlsx_preview_keeps_raw_xml_fallback() {
        let file = zip_fixture(&[(
            "xl/worksheets/sheet1.xml",
            br#"<worksheet><sheetData><row><c r="A1"><v>42</v></c></row></sheetData></worksheet>"#,
        )]);

        assert_eq!(
            extract_text(&file, "xlsx").unwrap(),
            "=== [Sheet: Sheet1] ===\n42"
        );
    }

    #[test]
    fn xls_preview_reads_ole_workbook() {
        fn record(workbook: &mut Vec<u8>, id: u16, data: &[u8]) {
            workbook.extend_from_slice(&id.to_le_bytes());
            workbook.extend_from_slice(&(data.len() as u16).to_le_bytes());
            workbook.extend_from_slice(data);
        }

        let mut workbook = Vec::new();
        let mut sheet = Vec::new();
        record(&mut sheet, 0x0809, &[0, 6, 0x10, 0]);
        let mut number = vec![0; 6];
        number.extend_from_slice(&42.0_f64.to_le_bytes());
        record(&mut sheet, 0x0203, &number);
        record(&mut sheet, 0x000A, &[]);

        record(&mut workbook, 0x0809, &[0, 6, 5, 0]);
        // The sheet starts after the globals BOF, BoundSheet8 and EOF records.
        let mut bound_sheet = 31_u32.to_le_bytes().to_vec();
        bound_sheet.extend_from_slice(b"\0\0\x07\0Example");
        record(&mut workbook, 0x0085, &bound_sheet);
        record(&mut workbook, 0x000A, &[]);
        assert_eq!(workbook.len(), 31);
        workbook.extend_from_slice(&sheet);

        let mut compound = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        compound
            .create_stream("/Workbook")
            .unwrap()
            .write_all(&workbook)
            .unwrap();
        let bytes = compound.into_inner().into_inner();

        assert_eq!(
            extract_text(&bytes, "xls").unwrap(),
            "=== [Sheet: Example] ===\n42"
        );
    }

    #[test]
    fn snippet_lines_skips_leading_blank_lines() {
        let text = "\n\n   \n--- Slide 1 ---\nLine A\nLine B\n";
        assert_eq!(snippet_lines(text, 2), "--- Slide 1 ---\nLine A");
    }

    #[test]
    fn extract_ooxml_thumbnail_reads_embedded_cover_image() {
        let png_stub = b"\x89PNG\r\n\x1a\nFAKEPNGDATA";
        let bytes = zip_fixture(&[("docProps/thumbnail.png", png_stub)]);
        assert_eq!(extract_ooxml_thumbnail(&bytes).as_deref(), Some(png_stub.as_slice()));
    }

    #[test]
    fn hayro_pdf_visual_preview_renders_valid_png() {
        let minimal_pdf = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] >> endobj\n\
xref\n0 4\n\
0000000000 65535 f \n\
0000000009 00000 n \n\
0000000058 00000 n \n\
0000000115 00000 n \n\
trailer << /Size 4 /Root 1 0 R >>\nstartxref\n185\n%%EOF\n";
        let pages = render_visual_pages(minimal_pdf, "pdf", 2);
        assert_eq!(pages.len(), 1);
        assert!(pages[0].starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn resvg_svg_visual_preview_renders_valid_png() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="80"><rect width="120" height="80" fill="#2563eb"/></svg>"##;
        let pages = render_visual_pages(svg, "svg", 1);
        assert_eq!(pages.len(), 1);
        assert!(pages[0].starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn zip_archive_preview_lists_entries_and_ratio() {
        let bytes = zip_fixture(&[("src/main.rs", b"fn main() {}"), ("README.md", b"# Hi")]);
        let text = extract_text(&bytes, "zip").unwrap();
        assert!(text.contains("Archive: 2 mục"));
        assert!(text.contains("src/main.rs"));
        assert!(text.contains("README.md"));
    }

    #[test]
    fn json_preview_pretty_prints_minified_payload() {
        let text = extract_text(br#"{"a":1,"b":[2,3]}"#, "json").unwrap();
        assert!(text.contains("\n  \"a\": 1,"));
    }
}
