//! 云端正文是按换行拼接的片段。兼容写法参考 LaelLuo/mi_note_mcp 的 converter.ts
//! 与 Lpmvb/minote-mcp 的格式示例。对齐属性是本客户端的兼容约定，跨端行为待实测。

use super::*;
use std::fmt::Write;

pub(crate) fn decode(source: &str) -> (String, Styles) {
    let normalized = source.replace("\r\n", "\n").replace('\r', "\n");
    let body = normalized
        .strip_prefix("<new-format/>")
        .map(|tail| tail.strip_prefix('\n').unwrap_or(tail))
        .unwrap_or(&normalized);
    let mut styles = Styles::default();
    let mut text = String::new();
    for (index, line) in body.split('\n').enumerate() {
        if index != 0 {
            append(&mut text, &mut styles, "\n", &Marks::default());
        }
        let mut paragraph = Paragraph::default();
        if line.contains('<') && line.contains('>') {
            let xml = format!("<root>{line}</root>");
            if let Ok(doc) = roxmltree::Document::parse(&xml) {
                for node in doc.root_element().children() {
                    read_node(
                        node,
                        &mut text,
                        &mut styles,
                        &mut paragraph,
                        Marks::default(),
                        0,
                    );
                }
                styles.paragraphs.push(paragraph);
                continue;
            }
        }
        append(&mut text, &mut styles, line, &Marks::default());
        styles.paragraphs.push(paragraph);
    }
    (text, styles)
}

fn append(text: &mut String, styles: &mut Styles, s: &str, marks: &Marks) {
    let start = text.len();
    text.push_str(s);
    push_span(&mut styles.spans, start..text.len(), marks.clone());
}

fn read_node(
    node: roxmltree::Node<'_, '_>,
    text: &mut String,
    styles: &mut Styles,
    p: &mut Paragraph,
    mut m: Marks,
    depth: usize,
) {
    if node.is_text() {
        append(text, styles, node.text().unwrap_or_default(), &m);
        return;
    }
    let tag = node.tag_name().name();
    let raw = || Arc::from(&node.document().input_text()[node.range()]);
    let object = if depth > 32 {
        Some(Object::Extension(raw()))
    } else {
        match tag {
            "new-format" => return,
            "text" | "input" | "bullet" | "order" | "quote" => {
                if let Some(indent) = node.attribute("indent").and_then(|v| v.parse::<u8>().ok()) {
                    p.indent = indent.saturating_sub(1).min(MAX_INDENT);
                }
                match node.attribute("align").or(node.attribute("text-align")) {
                    Some("center") => p.align = Align::Center,
                    Some("right") => p.align = Align::Right,
                    _ => {}
                }
                p.kind = match tag {
                    "input" => Kind::Task(node.attribute("checked") == Some("true")),
                    "bullet" => Kind::Bullet,
                    "order" => Kind::Number,
                    "quote" => Kind::Quote,
                    _ => p.kind,
                };
                None
            }
            "size" | "mid-size" | "h3-size" => {
                p.heading = match tag {
                    "size" => 1,
                    "mid-size" => 2,
                    _ => 3,
                };
                None
            }
            "a" => {
                m.link = node.attribute("href").map(Arc::from);
                None
            }
            "b" => {
                m.bold = true;
                None
            }
            "i" => {
                m.italic = true;
                None
            }
            "u" => {
                m.underline = true;
                None
            }
            "delete" | "s" => {
                m.strike = true;
                None
            }
            "background" => {
                let hex = node
                    .attribute("color")
                    .unwrap_or_default()
                    .trim_start_matches('#');
                m.highlight = u32::from_str_radix(hex, 16).ok().map(|value| {
                    if hex.len() == 6 {
                        (value << 8) | 255
                    } else {
                        value
                    }
                });
                None
            }
            "hr" => Some(Object::Rule),
            "img" if node.has_attribute("fileid") => Some(Object::Image {
                id: Arc::from(node.attribute("fileid").unwrap()),
                source: Some(raw()),
            }),
            _ if depth == 0
                && !matches!(tag, "sound" | "file" | "attachment")
                && !node.has_attribute("fileid") =>
            {
                append(
                    text,
                    styles,
                    &node.document().input_text()[node.range()],
                    &m,
                );
                return;
            }
            _ => Some(Object::Extension(raw())),
        }
    };
    if let Some(object) = object {
        styles.objects.insert(text.len(), object);
        append(text, styles, &OBJECT.to_string(), &Marks::default());
        return;
    }
    for child in node.children() {
        read_node(child, text, styles, p, m.clone(), depth + 1);
    }
}

pub(crate) fn plain_text(source: &str) -> String {
    if !source.contains('<') {
        return source.into();
    }
    decode(source).0.replace(OBJECT, "")
}

pub(crate) fn snippet(source: &str) -> String {
    plain_text(source).chars().take(200).collect()
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn inline(out: &mut String, value: &str, m: &Marks) {
    if value.is_empty() {
        return;
    }
    if let Some(href) = &m.link {
        let _ = write!(out, "<a href=\"{}\">", escape(href));
    }
    if let Some(color) = m.highlight {
        let _ = write!(out, "<background color=\"#{color:08x}\">");
    }
    let tags = [
        (m.bold, "b"),
        (m.italic, "i"),
        (m.underline, "u"),
        (m.strike, "delete"),
    ];
    for (enabled, tag) in tags {
        if enabled {
            let _ = write!(out, "<{tag}>");
        }
    }
    out.push_str(&escape(value));
    for (enabled, tag) in tags.into_iter().rev() {
        if enabled {
            let _ = write!(out, "</{tag}>");
        }
    }
    if m.highlight.is_some() {
        out.push_str("</background>");
    }
    if m.link.is_some() {
        out.push_str("</a>");
    }
}

impl Styles {
    pub fn encode(&self, text: &str, original: &str) -> String {
        if self.objects.is_empty()
            && self.spans.iter().all(|s| s.marks == Marks::default())
            && self.paragraphs.iter().all(|p| *p == Paragraph::default())
            && !text.contains('<')
            && !original.contains('<')
        {
            return text.into();
        }
        let mut out = String::new();
        if original.starts_with("<new-format/>") {
            out.push_str("<new-format/>\n");
        }
        let mut offset = 0;
        let mut counters = [0u32; MAX_INDENT as usize + 1];
        for (index, line) in text.split('\n').enumerate() {
            if index != 0 {
                out.push('\n');
            }
            let p = self.paragraphs[index];
            let depth = p.indent as usize;
            counters[depth + 1..].fill(0);
            if p.kind == Kind::Number {
                counters[depth] += 1;
            } else {
                counters[depth] = 0;
            }
            let mut body = String::new();
            let end = offset + line.len();
            for (r, marks) in self.runs(offset..end) {
                let mut start = r.start;
                for (&key, object) in self.objects.range(r.clone()) {
                    inline(&mut body, &text[start..key], marks);
                    match object {
                        Object::Rule => body.push_str("<hr />"),
                        Object::Image {
                            source: Some(source),
                            ..
                        }
                        | Object::Extension(source) => body.push_str(source),
                        Object::Image { id, .. } => {
                            let _ = write!(
                                body,
                                "<img fileid=\"{}\" imgshow=\"0\" imgdes=\"\" />",
                                escape(id)
                            );
                        }
                    }
                    start = key + OBJECT.len_utf8();
                }
                inline(&mut body, &text[start..r.end], marks);
            }
            let single_object =
                line.len() == OBJECT.len_utf8() && self.objects.contains_key(&offset);
            offset = end + 1;
            if single_object && p == Paragraph::default() {
                out.push_str(&body);
                continue;
            }
            let heading = match p.heading {
                1 => "size",
                2 => "mid-size",
                3 => "h3-size",
                _ => "",
            };
            if !heading.is_empty() {
                body = format!("<{heading}>{body}</{heading}>");
            }
            let align = match p.align {
                Align::Left => "",
                Align::Center => " align=\"center\"",
                Align::Right => " align=\"right\"",
            };
            let attrs = format!("indent=\"{}\"{align}", p.indent + 1);
            match p.kind {
                Kind::Text => {
                    let _ = write!(out, "<text {attrs}>{body}</text>");
                }
                Kind::Bullet => {
                    let _ = write!(out, "<bullet {attrs} />{body}");
                }
                Kind::Number => {
                    let _ = write!(
                        out,
                        "<order {attrs} inputnumber=\"{}\" />{body}",
                        counters[depth]
                    );
                }
                Kind::Task(checked) => {
                    let state = if checked { " checked=\"true\"" } else { "" };
                    let _ = write!(out, "<input type=\"checkbox\" {attrs}{state} />{body}");
                }
                Kind::Quote if p.indent == 0 && align.is_empty() => {
                    let _ = write!(out, "<quote>{body}</quote>");
                }
                Kind::Quote => {
                    let _ = write!(out, "<quote {attrs}>{body}</quote>");
                }
            }
        }
        out
    }
}
