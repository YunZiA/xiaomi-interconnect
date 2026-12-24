use super::*;

#[test]
fn inline_selection_and_overlapping_runs_roundtrip_without_markup_in_text() {
    let (text, mut styles) = decode("甲乙🍎丙");
    styles.apply(&text, 0.."甲乙".len(), Format::Bold);
    for format in [
        Format::Italic,
        Format::Underline,
        Format::Strike,
        Format::Highlight,
    ] {
        styles.apply(&text, "甲".len()..text.len(), format);
    }
    let xml = styles.encode(&text, "");
    let (visible, restored) = decode(&xml);
    assert_eq!(visible, "甲乙🍎丙");
    assert_eq!(styles, restored);
    assert!(restored.active(&visible, &(3..6), None, Format::Bold));
    assert!(!restored.active(&visible, &(3..visible.len()), None, Format::Bold));
    assert_eq!(snippet(&xml), visible);
}

#[test]
fn paragraph_selection_excludes_the_end_at_the_next_line_start() {
    let (text, mut styles) = decode("甲\n乙\n丙");
    for f in [
        Format::Heading(3),
        Format::Number,
        Format::Center,
        Format::Indent,
    ] {
        styles.apply(&text, 0..8, f);
    }
    assert_eq!(styles.paragraphs[2], Paragraph::default());
    let xml = styles.encode(&text, "");
    assert!(xml.contains("inputnumber=\"2\""));
    assert_eq!(decode(&xml), (text.clone(), styles.clone()));
    styles.apply(&text, 0..8, Format::Center);
    styles.apply(&text, 0..8, Format::Outdent);
    assert!(!styles.can_apply(&text, &(0..0), Format::Outdent));
    assert_eq!(styles.paragraphs[0].align, Align::Left);
}

#[test]
fn splitting_a_completed_task_continues_with_an_unchecked_item() {
    let (mut text, mut styles) = decode("<input type=\"checkbox\" checked=\"true\" />买票");
    styles.replace(&text, text.len()..text.len(), "\n", None);
    text.push('\n');
    assert_eq!(styles.paragraphs[1].kind, Kind::Task(false));
    let xml = styles.encode(&text, "");
    assert_eq!(decode(&xml), (text, styles));
}

#[test]
fn replacement_moves_preserved_attachments_and_removes_only_selected_objects() {
    let (mut text, mut styles) = decode("<new-format/>\n<text indent=\"1\">原文</text>\n<img fileid=\"example-photo\" imgdes=\"说明\" />\n<sound fileid=\"example-audio\" />");
    styles.replace(&text, 0..6, "🍎", None);
    text.replace_range(0..6, "🍎");
    let start = text.find(OBJECT).unwrap();
    assert_eq!(styles.objects.keys().next(), Some(&start));
    assert!(styles.encode(&text, "").contains("imgdes=\"说明\""));
    styles.replace(&text, start..start + 4, "", None);
    text.replace_range(start..start + 4, "");
    let xml = styles.encode(&text, "");
    assert!(!xml.contains("example-photo"));
    assert!(xml.contains("<sound fileid=\"example-audio\" />"));
    assert_eq!(decode(&xml), (text, styles));
}

#[test]
fn pasted_symbols_links_and_literal_markup_remain_text() {
    let (text, mut styles) = decode("a < b & c **原样**");
    styles.apply(&text, 0..text.len(), Format::Bold);
    let xml = styles.encode(&text, "");
    assert_eq!(decode(&xml), (text, styles));
    let (text, mut styles) = decode(
        "<text indent=\"1\"><a href=\"https://example.invalid/?a=1&amp;b=2\">示例</a></text>",
    );
    styles.apply(&text, 0..text.len(), Format::Italic);
    assert_eq!(decode(&styles.encode(&text, "")), (text, styles));
}
