//! OOXML（docx/xlsx/pptx）解包与 XML 解析共享基建。
//! OOXML = zip 容器 + XML 部件；三种格式复用 open_zip/read_part。
//!
//! 安全注意：上传的 docx/xlsx/pptx 是不可信输入，zip 中央目录中声明的
//! 解压大小（`size`）等头部字段可被伪造，绝不能据此分配内存或限制读取。

use std::io::{Cursor, Read, Seek};

use quick_xml::events::{BytesRef, BytesStart, BytesText, Event};
use quick_xml::Reader;

use super::error::ExtractError;

/// 追加 `Text` 事件正文。
///
/// quick-xml 0.41+ 的 `Text` 内容已是 str 且不再内联实体引用（`&amp;` 等以独立的
/// `GeneralRef` 事件到达），`xml10_content` 做 EOL 归一化。
///
/// 读取器**不开** `trim_text`：事件拆分后 trim 会把 `A &amp; B` 两侧的空格连同
/// 文本块一起裁掉（得到 `A&B`）。这里改为跳过「纯空白」文本块（等价于旧版丢弃
/// 元素之间的缩进换行），实体两侧的语义空格原样保留；聚合结果的首尾空白由各
/// 调用方统一 `.trim()`。
fn push_text(out: &mut String, e: &BytesText<'_>) {
    let text = e.xml10_content();
    if text.trim().is_empty() {
        return;
    }
    out.push_str(&text);
}

/// 解析并追加 `GeneralRef` 事件：字符引用（`&#x...;` / `&#...;`）走
/// `resolve_char_ref`，命名实体走 `resolve_predefined_entity`（开启 `escape-html`
/// 时覆盖 HTML5 实体表）。无法解析的引用按旧行为静默忽略。
fn push_ref(out: &mut String, e: &BytesRef<'_>) {
    if let Ok(Some(ch)) = e.resolve_char_ref() {
        out.push(ch);
    } else if let Some(s) = quick_xml::escape::resolve_predefined_entity(e) {
        out.push_str(s);
    }
}

/// 单部件解压后字节上限（20MB，与二进制上传上限一致；真实 XML 部件远小于此）。
/// 上传的 zip 是不可信输入，deflate 解压膨胀比可达 ~1000:1，必须硬性封顶防止
/// 解压炸弹 OOM（见 `read_part`）。
const MAX_PART_BYTES: u64 = 20 * 1024 * 1024;

/// Excel 最大列数：列 XFD = 16,384 列（0 基列号有效范围 `0..MAX_XLSX_COLS`）。
/// 超过该上限的列号只可能来自不可信输入（如 `<c r="AAAAAA1">`），若据此
/// `row.resize` 会放大分配数 GB 内存（极小文件即可触发）→ 内存 DoS，
/// 解析时必须跳过（见 `push_cell`）。
const MAX_XLSX_COLS: usize = 16_384;

/// 打开 OOXML zip 容器（docx/xlsx/pptx 均为 zip 容器）。
///
/// # Errors
///
/// 当 `bytes` 不是合法 zip 格式时返回 `ExtractError::ParseFailed`。
pub fn open_zip(bytes: &[u8]) -> Result<zip::ZipArchive<Cursor<&[u8]>>, ExtractError> {
    zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| ExtractError::ParseFailed(format!("zip open: {e}")))
}

/// 读取 zip 内一个部件为 UTF-8 字符串。
///
/// 注意：不根据中央目录声明的 `part.size()` 预分配缓冲——该字段来自不可信
/// 的 zip 头部，可伪造为任意大（见模块注释）。改用 `Vec::new()` 按真实解压
/// 字节增长，并用 `Read::take(MAX_PART_BYTES + 1)` 硬性封顶解压后大小：即使
/// 头部伪造出超小尺寸，解压炸弹仍会在解压到上限后报 ParseFailed，绝不 OOM。
///
/// # Errors
///
/// 当部件不存在、解压后超过 `MAX_PART_BYTES`、IO 读取失败或内容非 UTF-8 时返回 `ExtractError::ParseFailed`。
pub fn read_part<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
) -> Result<String, ExtractError> {
    let part = archive
        .by_name(name)
        .map_err(|_| ExtractError::ParseFailed(format!("missing part: {name}")))?;
    let mut buf = Vec::new();
    part.take(MAX_PART_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| ExtractError::ParseFailed(format!("read part {name}: {e}")))?;
    if buf.len() > usize::try_from(MAX_PART_BYTES).unwrap_or(usize::MAX) {
        return Err(ExtractError::ParseFailed(format!(
            "part {name} exceeds {MAX_PART_BYTES} bytes"
        )));
    }
    String::from_utf8(buf).map_err(|_| ExtractError::ParseFailed(format!("part {name} not utf-8")))
}

/// docx → Markdown：段落按 w:p 边界；带 HeadingN 样式的段落转 `#`*N 标题。
///
/// # Errors
///
/// 当 `bytes` 非合法 zip、缺 `word/document.xml`、部件超过 20MB、XML 解析失败或文档无文本时返回 `ExtractError::ParseFailed`。
pub fn docx_to_markdown(bytes: &[u8]) -> Result<String, ExtractError> {
    let mut archive = open_zip(bytes)?;
    let xml = read_part(&mut archive, "word/document.xml")?;
    let mut reader = Reader::from_str(&xml);

    let mut out = String::new();
    let mut para_text = String::new(); // 当前段落累计文本
    let mut para_heading: Option<usize> = None; // 当前段落标题级别
    let mut in_paragraph = false;

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                "w:p" => {
                    in_paragraph = true;
                    para_text.clear();
                    para_heading = None;
                }
                "w:pStyle" => apply_pstyle(&mut para_heading, &e),
                _ => {}
            },
            // w:pStyle 是自闭合空元素（真实 Word 文档同样如此）→ Empty 事件。
            Ok(Event::Empty(e)) if e.name().as_ref() == "w:pStyle" => {
                apply_pstyle(&mut para_heading, &e);
            }
            Ok(Event::Text(e)) if in_paragraph => push_text(&mut para_text, &e),
            Ok(Event::GeneralRef(e)) if in_paragraph => push_ref(&mut para_text, &e),
            Ok(Event::End(e)) if e.name().as_ref() == "w:p" => {
                in_paragraph = false;
                let text = para_text.trim();
                if !text.is_empty() {
                    if let Some(level) = para_heading {
                        out.push_str(&"#".repeat(level.min(6)));
                        out.push(' ');
                        out.push_str(text);
                        out.push_str("\n\n");
                    } else {
                        out.push_str(text);
                        out.push_str("\n\n");
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(ExtractError::ParseFailed(format!("docx xml: {e}"))),
            _ => {}
        }
        buf.clear();
    }

    let result = out.trim().to_string();
    if result.is_empty() {
        return Err(ExtractError::ParseFailed("docx contains no text".into()));
    }
    Ok(result)
}

/// 从 w:pStyle 元素（Start 或 Empty 事件）读取 w:val 设置标题级别。
fn apply_pstyle(para_heading: &mut Option<usize>, elem: &BytesStart<'_>) {
    for attr in elem.attributes().flatten() {
        if attr.key.as_ref() == "w:val" {
            let val = attr.value.as_ref();
            if let Some(level) = parse_heading_level(val) {
                *para_heading = Some(level);
            }
        }
    }
}

/// "Heading1" → Some(1)；其余（含纯数字、中文样式名）→ None。
/// w:pStyle 的 w:val 是内部 styleId（内置标题始终为 HeadingN，与 UI 语言无关）。
fn parse_heading_level(style: &str) -> Option<usize> {
    let digits: String = style.chars().filter(char::is_ascii_digit).collect();
    if style.to_ascii_lowercase().starts_with("heading") {
        digits.parse().ok()
    } else {
        None
    }
}

/// xlsx → Markdown：每 sheet 一个 `## 表名` + Markdown 表格。
///
/// 设计简化：sheet 名按 `xl/worksheets/sheet<N>.xml` 的序号直接对应 workbook
/// `<sheet>` 声明序，不解析 `xl/_rels/workbook.xml.rels` 的 rId→目标文件映射
/// （严格实现应走 rels）。若遇到实际 sheet 顺序错乱的文件再补 rels 解析。
///
/// # Errors
///
/// 当 `bytes` 非合法 zip、缺少工作簿信息、sheet 部件超限或 XML 解析失败，或全部 sheet 为空时返回 `ExtractError::ParseFailed`。
pub fn xlsx_to_markdown(bytes: &[u8]) -> Result<String, ExtractError> {
    let mut archive = open_zip(bytes)?;
    let shared = read_shared_strings(&mut archive)?;
    let sheet_names = read_sheet_names(&mut archive)?;
    let mut out = String::new();
    for (idx, name) in sheet_names.iter().enumerate() {
        let part = format!("xl/worksheets/sheet{}.xml", idx + 1);
        // 部件缺失容忍：有些生成器从 sheet2 编号——找不到就跳过该 sheet。
        let Ok(xml) = read_part(&mut archive, &part) else {
            continue;
        };
        let rows = parse_sheet_rows(&xml, &shared)?;
        if rows.is_empty() {
            continue;
        }
        out.push_str("## ");
        out.push_str(name);
        out.push_str("\n\n");
        out.push_str(&rows_to_markdown_table(&rows));
        out.push_str("\n\n");
    }
    let result = out.trim().to_string();
    if result.is_empty() {
        return Err(ExtractError::ParseFailed("xlsx contains no data".into()));
    }
    Ok(result)
}

/// 解析 `xl/sharedStrings.xml`（可选部件，缺失则空表）：每个 `<si>` 内所有 `<t>`
/// 文本拼接为一条共享字符串。解析错误整体失败（不静默截断成残缺表）。
fn read_shared_strings<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
) -> Result<Vec<String>, ExtractError> {
    let Ok(xml) = read_part(archive, "xl/sharedStrings.xml") else {
        return Ok(Vec::new());
    };
    let mut reader = Reader::from_str(&xml);
    let mut strings = Vec::new();
    let mut in_si = false;
    let mut si_text = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().as_ref() == "si" => {
                in_si = true;
                si_text.clear();
            }
            Ok(Event::Text(e)) if in_si => push_text(&mut si_text, &e),
            Ok(Event::GeneralRef(e)) if in_si => push_ref(&mut si_text, &e),
            Ok(Event::End(e)) if e.name().as_ref() == "si" => {
                in_si = false;
                strings.push(std::mem::take(&mut si_text));
            }
            // 空 `<si/>`（Empty 事件）是合法 OOXML：占一个下标、无文本。
            // 跳过会导致后续所有共享字符串下标前移一位 → 单元格 t="s" 解析错位。
            Ok(Event::Empty(e)) if e.name().as_ref() == "si" => {
                strings.push(String::new());
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(ExtractError::ParseFailed(format!("sharedStrings xml: {e}"))),
            _ => {}
        }
        buf.clear();
    }
    Ok(strings)
}

/// 解析 `xl/workbook.xml` 的 `<sheet name="...">` 属性得 sheet 名列表。
/// `<sheet>` 是自闭合元素（Empty 事件），显式闭合（Start）也兼容。
fn read_sheet_names<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
) -> Result<Vec<String>, ExtractError> {
    let xml = read_part(archive, "xl/workbook.xml")?;
    let mut reader = Reader::from_str(&xml);
    let mut names = Vec::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e) | Event::Empty(e)) if e.name().as_ref() == "sheet" => {
                if let Some(name) = elem_attr(&e, "name") {
                    names.push(name);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(ExtractError::ParseFailed(format!("workbook xml: {e}"))),
            _ => {}
        }
        buf.clear();
    }
    Ok(names)
}

/// 解析 sheet 工作表的 `<row>`/`<c>`：返回每行按列号定位的文本（缺失列补空）。
/// 解析错误整体失败（不静默截断成残缺表格）。
fn parse_sheet_rows(xml: &str, shared: &[String]) -> Result<Vec<Vec<String>>, ExtractError> {
    let mut reader = Reader::from_str(xml);
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell: Option<Cell> = None;
    let mut in_value = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                "row" => row.clear(),
                "c" => cell = Some(Cell::from_elem(&e)),
                // 只收集 `<v>` 内的文本，避免 `<f>`（公式）污染值。
                "v" => {
                    in_value = true;
                    if let Some(c) = &mut cell {
                        c.value.clear();
                    }
                }
                _ => {}
            },
            // 自闭合空单元格（`<c r="A1" t="s"/>`，无 `<v>`）：有位置信息，值为空。
            Ok(Event::Empty(e)) if e.name().as_ref() == "c" => {
                cell = Some(Cell::from_elem(&e));
            }
            Ok(Event::Text(e)) if in_value => {
                if let Some(c) = &mut cell {
                    push_text(&mut c.value, &e);
                }
            }
            Ok(Event::GeneralRef(e)) if in_value => {
                if let Some(c) = &mut cell {
                    push_ref(&mut c.value, &e);
                }
            }
            Ok(Event::End(e)) => match e.name().as_ref() {
                "v" => in_value = false,
                "c" => {
                    in_value = false;
                    if let Some(c) = cell.take() {
                        push_cell(&mut row, c, shared);
                    }
                }
                "row" => {
                    in_value = false;
                    if !row.is_empty() {
                        rows.push(std::mem::take(&mut row));
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => return Err(ExtractError::ParseFailed(format!("sheet xml: {e}"))),
            _ => {}
        }
        buf.clear();
    }
    Ok(rows)
}

/// 解析中的单元格：列位置（无 r 属性则按序追加）+ 是否共享字符串 + `<v>` 原始值。
struct Cell {
    col: Option<usize>,
    shared: bool,
    value: String,
}

impl Cell {
    /// 从 `<c>` 的 r/t 属性初始化（值在 `<v>` 文本中累计）。
    fn from_elem(elem: &BytesStart<'_>) -> Self {
        let mut col = None;
        let mut shared = false;
        for attr in elem.attributes().flatten() {
            match attr.key.as_ref() {
                "r" => col = Some(col_index(&attr.value)),
                "t" => shared = attr.value.as_ref() == "s",
                _ => {}
            }
        }
        Self {
            col,
            shared,
            value: String::new(),
        }
    }
}

/// 把一个单元格落进行：共享字符串按下标查表；`t="str"`/无 `t` 取字面值；
/// 有列号则补空单元格到对应列，无列号则按序追加。列号超 `MAX_XLSX_COLS`
/// （不可信输入的放大 DoS 向量）时跳过该 cell，不据此分配内存。
fn push_cell(row: &mut Vec<String>, cell: Cell, shared: &[String]) {
    let text = if cell.shared {
        cell.value
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|idx| shared.get(idx))
            .cloned()
            .unwrap_or_default()
    } else {
        cell.value
    };
    let text = text.trim().to_string();
    match cell.col {
        Some(col) => {
            // 超限列号（≥ XFD 上限）只可能来自不可信输入：resize 到该列会放大
            // 分配数 GB 内存 → OOM。跳过该 cell（不分配），其余正常 cell 继续解析。
            if col >= MAX_XLSX_COLS {
                tracing::debug!(col, "skipping xlsx cell: column exceeds max");
                return;
            }
            if row.len() <= col {
                row.resize(col + 1, String::new());
            }
            row[col] = text;
        }
        None => row.push(text),
    }
}

/// 行集合 → Markdown 表格：首行表头，`| --- |` 分隔行，之后数据行。
fn rows_to_markdown_table(rows: &[Vec<String>]) -> String {
    let Some((header, body)) = rows.split_first() else {
        return String::new();
    };
    let mut out = String::new();
    out.push_str(&markdown_row(header));
    out.push('\n');
    out.push_str(&separator_row(header.len()));
    for row in body {
        out.push('\n');
        out.push_str(&markdown_row(row));
    }
    out.push('\n');
    out
}

fn markdown_row(cells: &[String]) -> String {
    let parts: Vec<String> = cells.iter().map(|c| escape_cell(c)).collect();
    let mut row = String::from("| ");
    row.push_str(&parts.join(" | "));
    row.push_str(" |");
    row
}

fn separator_row(cols: usize) -> String {
    let mut sep = String::from("|");
    for _ in 0..cols {
        sep.push_str(" --- |");
    }
    sep
}

/// 单元格转义：`|` → `\|`，换行 → 空格。
fn escape_cell(cell: &str) -> String {
    cell.replace('|', "\\|").replace(['\n', '\r'], " ")
}

/// Excel 列号引用 → 0 基列号："A"→0, "B"→1, "Z"→25, "AA"→26；无字母（纯行号）→ 0。
/// 用饱和运算防御超长列名（不可信输入）的溢出。
fn col_index(cell_ref: &str) -> usize {
    let mut idx = 0usize;
    for c in cell_ref.bytes() {
        let c = c.to_ascii_uppercase();
        if c.is_ascii_uppercase() {
            idx = idx
                .saturating_mul(26)
                .saturating_add((c - b'A') as usize + 1);
        } else {
            break;
        }
    }
    idx.saturating_sub(1)
}

/// 读取元素指定属性的文本值。
fn elem_attr(elem: &BytesStart<'_>, key: &str) -> Option<String> {
    elem.attributes()
        .flatten()
        .find(|a| a.key.as_ref() == key)
        .map(|a| a.value.into_owned())
}

/// pptx → Markdown：每页一个 `## 标题` section，页面备注作 blockquote。
///
/// # Errors
///
/// 当 `bytes` 非合法 zip、幻灯片 XML 解析失败，或全部幻灯片无文本时返回 `ExtractError::ParseFailed`。
pub fn pptx_to_markdown(bytes: &[u8]) -> Result<String, ExtractError> {
    let mut archive = open_zip(bytes)?;
    let mut out = String::new();
    for (num, part) in slide_parts(&archive) {
        // 部件缺失/损坏：跳过该页，不整体失败。
        let Ok(xml) = read_part(&mut archive, &part) else {
            continue;
        };
        let blocks = parse_slide_blocks(&xml)?;
        let Some((title, rest)) = blocks.split_first() else {
            continue;
        };
        out.push_str("## ");
        out.push_str(title);
        out.push_str("\n\n");
        for block in rest {
            out.push_str(block);
            out.push_str("\n\n");
        }
        if let Some(notes) = read_notes(&mut archive, num)? {
            out.push_str("> 备注：");
            out.push_str(&notes);
            out.push_str("\n\n");
        }
    }
    let result = out.trim().to_string();
    if result.is_empty() {
        return Err(ExtractError::ParseFailed("pptx contains no text".into()));
    }
    Ok(result)
}

/// 枚举 zip 内 `ppt/slides/slideN.xml`（按 N 升序）为 (N, 部件名) 列表。
fn slide_parts<R: Read + Seek>(archive: &zip::ZipArchive<R>) -> Vec<(usize, String)> {
    const PREFIX: &str = "ppt/slides/slide";
    const SUFFIX: &str = ".xml";
    // zip 9.x 的 `file_names()` 逐项返回 `ZipResult<Cow<str>>`（0.6 是 &str）：
    // 非 UTF-8 / 损坏条目名直接跳过，不影响其余幻灯片。
    let mut parts: Vec<(usize, String)> = archive
        .file_names()
        .flatten()
        .filter(|n| n.starts_with(PREFIX) && n.ends_with(SUFFIX))
        .filter_map(|n| {
            let digits = n.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
            digits.parse::<usize>().ok().map(|num| (num, n.to_string()))
        })
        .collect();
    parts.sort_unstable_by_key(|(num, _)| *num);
    parts
}

/// 解析单页 slide XML：按 `<p:sp>`（shape）分组 `<a:t>` 文本，shape 内段落以
/// 换行分隔；返回非空文本块（首个即标题）。解析错误整体失败。
fn parse_slide_blocks(xml: &str) -> Result<Vec<String>, ExtractError> {
    let mut reader = Reader::from_str(xml);
    let mut blocks = Vec::new();
    let mut in_shape = false;
    let mut in_para = false;
    let mut in_text = false;
    let mut shape_text = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                "p:sp" => {
                    in_shape = true;
                    in_para = false;
                    in_text = false;
                    shape_text.clear();
                }
                "a:p" if in_shape => {
                    if !shape_text.is_empty() {
                        shape_text.push('\n');
                    }
                    in_para = true;
                }
                "a:t" if in_para => in_text = true,
                _ => {}
            },
            Ok(Event::Text(e)) if in_text => push_text(&mut shape_text, &e),
            Ok(Event::GeneralRef(e)) if in_text => push_ref(&mut shape_text, &e),
            Ok(Event::End(e)) => match e.name().as_ref() {
                "a:t" => in_text = false,
                "a:p" => in_para = false,
                "p:sp" => {
                    in_shape = false;
                    in_para = false;
                    in_text = false;
                    let text = shape_text.trim().to_string();
                    if !text.is_empty() {
                        blocks.push(text);
                    }
                    shape_text.clear();
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => return Err(ExtractError::ParseFailed(format!("slide xml: {e}"))),
            _ => {}
        }
        buf.clear();
    }
    Ok(blocks)
}

/// 对应页码的备注页（`ppt/notesSlides/notesSlideN.xml`，可选）：收集所有 `<a:t>`
/// 文本，无文本返回 None。部件缺失容忍（None）；已存在部件的解析错误整体失败。
fn read_notes<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    num: usize,
) -> Result<Option<String>, ExtractError> {
    let part = format!("ppt/notesSlides/notesSlide{num}.xml");
    let Ok(xml) = read_part(archive, &part) else {
        return Ok(None);
    };
    let texts = collect_a_t_texts(&xml)?;
    if texts.is_empty() {
        return Ok(None);
    }
    Ok(Some(texts.join("\n")))
}

/// 收集 XML 中所有 `<a:t>` 文本（按文档序，单条去首尾空白、空条丢弃）。
/// 解析错误整体失败。
fn collect_a_t_texts(xml: &str) -> Result<Vec<String>, ExtractError> {
    let mut reader = Reader::from_str(xml);
    let mut texts = Vec::new();
    let mut in_text = false;
    let mut cur = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().as_ref() == "a:t" => {
                in_text = true;
                cur.clear();
            }
            Ok(Event::Text(e)) if in_text => push_text(&mut cur, &e),
            Ok(Event::GeneralRef(e)) if in_text => push_ref(&mut cur, &e),
            Ok(Event::End(e)) if e.name().as_ref() == "a:t" => {
                in_text = false;
                let text = cur.trim().to_string();
                if !text.is_empty() {
                    texts.push(text);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(ExtractError::ParseFailed(format!("a:t texts xml: {e}"))),
            _ => {}
        }
        buf.clear();
    }
    Ok(texts)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 程序化生成最小 docx（word/document.xml 含两段文本 + 一级标题），
    /// 供本模块与 ingest 任务（Task 6）复用。
    pub(crate) fn make_test_docx() -> Vec<u8> {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#).unwrap();
            zip.start_file("word/document.xml", opts).unwrap();
            // 含中文，不能用 br# 字节串（字节串字面量仅限 ASCII），转普通字符串写字节。
            let document_xml = r#"<?xml version="1.0"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:body>
<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>安装指南</w:t></w:r></w:p>
<w:p><w:r><w:t>第一步：下载。</w:t></w:r></w:p>
</w:body></w:document>"#;
            zip.write_all(document_xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn docx_extracts_headings_and_paragraphs() {
        let out = docx_to_markdown(&make_test_docx()).unwrap();
        assert!(out.contains("# 安装指南"), "got: {out}");
        assert!(out.contains("第一步：下载。"), "got: {out}");
    }

    /// quick-xml 0.41+ 把文本与实体拆成 Text / GeneralRef 两类事件：命名实体
    /// （`&amp;`/`&lt;`）与字符引用（`&#x4E2D;`）都必须还原为文本，不能丢字。
    #[test]
    fn docx_entities_are_resolved() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("word/document.xml", opts).unwrap();
            let document_xml = r#"<?xml version="1.0"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:body><w:p><w:r><w:t>A &amp; B &#x4E2D;&lt;C&gt;</w:t></w:r></w:p></w:body></w:document>"#;
            zip.write_all(document_xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        let out = docx_to_markdown(&buf.into_inner()).unwrap();
        assert!(out.contains("A & B 中<C>"), "got: {out}");
    }

    #[test]
    fn docx_rejects_missing_document_xml() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(b"<Types/>").unwrap();
            zip.finish().unwrap();
        }
        assert!(matches!(
            docx_to_markdown(&buf.into_inner()),
            Err(ExtractError::ParseFailed(_))
        ));
    }

    /// 最小 xlsx：sharedStrings + 单 sheet 两行两列。
    /// 供本模块与 ingest 任务（Task 6）复用。
    pub(crate) fn make_test_xlsx() -> Vec<u8> {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#).unwrap();
            zip.start_file("xl/sharedStrings.xml", opts).unwrap();
            // 文本含中文，不能写进 br# 字节串（字节串字面量仅限 ASCII），转普通字符串写字节。
            let shared = r#"<?xml version="1.0"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="4" uniqueCount="4">
<si><t>姓名</t></si><si><t>年龄</t></si><si><t>张三</t></si><si><t>30</t></si>
</sst>"#;
            zip.write_all(shared.as_bytes()).unwrap();
            zip.start_file("xl/workbook.xml", opts).unwrap();
            let workbook = r#"<?xml version="1.0"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
<sheets><sheet name="员工表" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
            zip.write_all(workbook.as_bytes()).unwrap();
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            let sheet = r#"<?xml version="1.0"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<sheetData>
<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
<row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2" t="s"><v>3</v></c></row>
</sheetData></worksheet>"#;
            zip.write_all(sheet.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn xlsx_extracts_markdown_table() {
        let out = xlsx_to_markdown(&make_test_xlsx()).unwrap();
        assert!(out.contains("## 员工表"), "got: {out}");
        assert!(out.contains("| 姓名 | 年龄 |"), "got: {out}");
        assert!(out.contains("| 张三 | 30 |"), "got: {out}");
    }

    /// sharedStrings 首个条目为空 `<si/>`（合法 OOXML）：占一个下标，
    /// 后续下标不得整体前移，单元格 `t="s"` 引用必须仍解析到正确字符串。
    #[test]
    fn xlsx_empty_shared_string_does_not_shift_indices() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(b"<Types/>").unwrap();
            zip.start_file("xl/sharedStrings.xml", opts).unwrap();
            // 文本含中文，不能写进 br# 字节串（字节串字面量仅限 ASCII），转普通字符串写字节。
            let shared = r#"<?xml version="1.0"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="3" uniqueCount="3">
<si/><si><t>姓名</t></si><si><t>年龄</t></si>
</sst>"#;
            zip.write_all(shared.as_bytes()).unwrap();
            zip.start_file("xl/workbook.xml", opts).unwrap();
            zip.write_all(br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheets><sheet name="S" sheetId="1"/></sheets></workbook>"#).unwrap();
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            // 下标 1/2 分别对应「姓名」「年龄」；若空 `<si/>` 被跳过，此处会错位成
            // 「姓名」→「姓名」、B1 越界为空。
            let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<sheetData>
<row r="1"><c r="A1" t="s"><v>1</v></c><c r="B1" t="s"><v>2</v></c></row>
</sheetData></worksheet>"#;
            zip.write_all(sheet.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        let out = xlsx_to_markdown(&buf.into_inner()).unwrap();
        assert!(out.contains("| 姓名 | 年龄 |"), "got: {out}");
    }

    /// 无 sharedStrings 的 xlsx：`t="str"`/无 `t` 单元格取字面值，`|` 需转义。
    #[test]
    fn xlsx_literal_values_without_shared_strings() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(b"<Types/>").unwrap();
            zip.start_file("xl/workbook.xml", opts).unwrap();
            zip.write_all(br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheets><sheet name="literal" sheetId="1"/></sheets></workbook>"#).unwrap();
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            // 单元格文本含中文/竖线，不能写进 br# 字节串，转普通字符串写字节。
            let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<sheetData>
<row r="1"><c r="A1" t="str"><v>名称|数量</v></c><c r="B1"><v>42</v></c></row>
</sheetData></worksheet>"#;
            zip.write_all(sheet.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        let out = xlsx_to_markdown(&buf.into_inner()).unwrap();
        assert!(out.contains("| 名称\\|数量 | 42 |"), "got: {out}");
    }

    /// 最小 pptx：两页，页 1 有标题+要点，页 2 有标题+备注。
    /// 供本模块与 ingest 任务（Task 6）复用。
    pub(crate) fn make_test_pptx() -> Vec<u8> {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#).unwrap();
            let slide1 = r#"<?xml version="1.0"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
<p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/>
<p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>产品方案</a:t></a:r></a:p></p:txBody>
</p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Content Placeholder 2"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/>
<p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>要点一</a:t></a:r></a:p></p:txBody>
</p:sp>
</p:spTree></p:cSld></p:sld>"#;
            zip.start_file("ppt/slides/slide1.xml", opts).unwrap();
            zip.write_all(slide1.as_bytes()).unwrap();
            let slide2 = r#"<?xml version="1.0"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
<p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/>
<p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>总结</a:t></a:r></a:p></p:txBody>
</p:sp>
</p:spTree></p:cSld></p:sld>"#;
            zip.start_file("ppt/slides/slide2.xml", opts).unwrap();
            zip.write_all(slide2.as_bytes()).unwrap();
            let notes = r#"<?xml version="1.0"?>
<p:notes xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
<p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="Notes Text"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/>
<p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>强调三点</a:t></a:r></a:p></p:txBody>
</p:sp>
</p:spTree></p:cSld></p:notes>"#;
            zip.start_file("ppt/notesSlides/notesSlide2.xml", opts)
                .unwrap();
            zip.write_all(notes.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn pptx_extracts_sections_with_notes() {
        let out = pptx_to_markdown(&make_test_pptx()).unwrap();
        assert!(out.contains("## 产品方案"), "got: {out}");
        assert!(out.contains("要点一"), "got: {out}");
        assert!(out.contains("## 总结"), "got: {out}");
        assert!(out.contains("备注：强调三点"), "got: {out}");
    }

    #[test]
    fn pptx_empty_slides_parse_failed() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(b"<Types/>").unwrap();
            // 只有一张空幻灯片（无任何 p:sp 文本）。
            let slide = r#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
<p:cSld><p:spTree></p:spTree></p:cSld></p:sld>"#;
            zip.start_file("ppt/slides/slide1.xml", opts).unwrap();
            zip.write_all(slide.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        assert!(matches!(
            pptx_to_markdown(&buf.into_inner()),
            Err(ExtractError::ParseFailed(_))
        ));
    }

    /// 回归（Finding #1）：zip 解压炸弹——document.xml 是 25MB 零的 deflate
    /// （~1000:1 膨胀比，压缩后仅 ~25KB）。`read_part` 的 20MB 硬上限必须在
    /// 解压到上限后报 ParseFailed，绝不 OOM、也绝不甘于静默成功。
    #[test]
    fn docx_zip_bomb_part_capped() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(b"<Types/>").unwrap();
            zip.start_file("word/document.xml", opts).unwrap();
            zip.write_all(&vec![0u8; 25 * 1024 * 1024]).unwrap();
            zip.finish().unwrap();
        }
        let err = docx_to_markdown(&buf.into_inner()).unwrap_err();
        assert!(
            matches!(err, ExtractError::ParseFailed(ref m) if m.contains("exceeds")),
            "expected size-cap ParseFailed, got: {err}"
        );
    }

    /// 回归（Finding #3）：sheet XML 前半段合法、后半段损坏（闭合标签与 `<row>`
    /// 不匹配）→ 必须 ParseFailed，不得静默截断成 Ok 的残缺表格。
    #[test]
    fn xlsx_garbage_sheet_fails_not_truncates() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(b"<Types/>").unwrap();
            zip.start_file("xl/workbook.xml", opts).unwrap();
            zip.write_all(br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheets><sheet name="S" sheetId="1"/></sheets></workbook>"#).unwrap();
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            // 首行合法；第二行 `<c>` 闭合后出现与 `<row>` 不匹配的 `</roX>`
            // → quick-xml 在事件流中途报 EndEventMismatch。
            let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<sheetData>
<row r="1"><c r="A1"><v>ok</v></c></row>
<row r="2"><c r="A2"><v>good</v></c></roX>
</sheetData></worksheet>"#;
            zip.write_all(sheet.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        assert!(matches!(
            xlsx_to_markdown(&buf.into_inner()),
            Err(ExtractError::ParseFailed(_))
        ));
    }

    /// 回归（列号放大内存 DoS）：超限列号（`AAAAAA1` → 0 基 ≈ 1.2e7 列）若触发
    /// `row.resize` 会分配数 GB 内存。该 cell 必须被跳过（不分配），
    /// 其余正常 cell 继续解析，整体不得 panic 或 OOM。
    #[test]
    fn xlsx_over_limit_column_skipped_not_oom() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(b"<Types/>").unwrap();
            zip.start_file("xl/workbook.xml", opts).unwrap();
            zip.write_all(br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheets><sheet name="S" sheetId="1"/></sheets></workbook>"#).unwrap();
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            // 首列正常、次列超限（AAAAAA1）、第三列正常：超限 cell 应被静默跳过。
            let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<sheetData>
<row r="1"><c r="A1"><v>ok</v></c><c r="AAAAAA1"><v>evil</v></c><c r="B1"><v>fine</v></c></row>
</sheetData></worksheet>"#;
            zip.write_all(sheet.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        let out = xlsx_to_markdown(&buf.into_inner()).unwrap();
        assert!(
            out.contains("| ok | fine |"),
            "normal cells must parse: {out}"
        );
        assert!(
            !out.contains("evil"),
            "over-limit cell must be skipped: {out}"
        );
    }

    /// push_cell 直接单测：超限列号不分配、不写坏已有列。
    #[test]
    fn push_cell_skips_over_limit_column() {
        let mut row = vec!["ok".to_string()];
        push_cell(
            &mut row,
            Cell {
                col: Some(MAX_XLSX_COLS),
                shared: false,
                value: "evil".into(),
            },
            &[],
        );
        assert_eq!(row.len(), 1, "over-limit cell must not grow the row");
        assert_eq!(row[0], "ok");
    }

    /// push_cell 直接单测：最大合法列 XFD（0 基 `MAX_XLSX_COLS - 1`）行为不变。
    #[test]
    fn push_cell_places_last_valid_column() {
        let mut row = Vec::new();
        push_cell(
            &mut row,
            Cell {
                col: Some(MAX_XLSX_COLS - 1),
                shared: false,
                value: "xfd".into(),
            },
            &[],
        );
        assert_eq!(row.len(), MAX_XLSX_COLS, "XFD must resize to full width");
        assert_eq!(row[MAX_XLSX_COLS - 1], "xfd");
    }
}
