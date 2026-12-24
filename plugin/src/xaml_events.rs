use std::ops::Range as ByteRange;

use openidea_plugin::providers::{CodeAction, Document};
use openidea_plugin::{Diagnostic, Error, Range, Severity, TextEdit, host, text};

use crate::{AVALONIA_XMLNS, XAML_XMLNS, axaml_diagnostics::control_members, chinese_ui,
    find_csharp_type, is_cs_ident_char, range_for, same_path};

struct Event<'a> {
    name: &'a str,
    argument: &'static str,
    control_name: Option<&'a str>,
    attribute: ByteRange<usize>,
    value: ByteRange<usize>,
}

fn empty_events<'a, 'input: 'a>(
    document: &'a roxmltree::Document<'input>,
) -> impl Iterator<Item = Event<'a>> + 'a {
    document.descendants().filter(|node| {
        node.is_element() && node.tag_name().namespace() == Some(AVALONIA_XMLNS)
    }).flat_map(|node| {
        let members = control_members(node.tag_name().name());
        node.attributes().filter_map(move |attribute| {
            if attribute.namespace().is_some() || !attribute.value().trim().is_empty() {
                return None;
            }
            let argument = members?.get(attribute.name())?.strip_prefix("#event:")?;
            if argument.is_empty() {
                return None;
            }
            Some(Event {
                name: attribute.name(),
                argument,
                control_name: node.attribute((XAML_XMLNS, "Name")).or_else(|| node.attribute("Name")),
                attribute: attribute.range(),
                value: attribute.range_value(),
            })
        })
    })
}

pub(super) fn diagnostics(
    source: &str, document: &roxmltree::Document<'_>, chinese: bool,
) -> Vec<Diagnostic> {
    if document.root_element().attribute((XAML_XMLNS, "Class")).is_none() {
        return Vec::new();
    }
    empty_events(document).take(20).map(|event| {
        Diagnostic::new(
            range_for(source, event.attribute.start, event.attribute.end),
            Severity::Hint,
            if chinese {
                format!("可通过快速修复生成 {} 事件处理方法。", event.name)
            } else {
                format!("Use the quick fix to generate a handler for {}.", event.name)
            },
        ).code("AVXAML103")
    }).collect()
}

pub(super) fn action(doc: &Document, selection: Range) -> Option<CodeAction> {
    let start = text::offset(&doc.text, selection.start)?;
    let end = text::offset(&doc.text, selection.end)?;
    let document = roxmltree::Document::parse(&doc.text).ok()?;
    document.root_element().attribute((XAML_XMLNS, "Class"))?;
    let event = empty_events(&document).find(|event| {
        event.attribute.start <= end && start < event.attribute.end
    })?;
    Some(CodeAction {
        title: if chinese_ui() {
            format!("生成 {} 事件处理方法", event.name)
        } else {
            format!("Generate {} event handler", event.name)
        },
        kind: Some("quickfix".into()),
        preferred: true,
        edits: Vec::new(),
        data: Some(format!("{}:{}", doc.version, event.attribute.start)),
    })
}

pub(super) fn resolve(doc: &Document, mut action: CodeAction) -> Result<CodeAction, Error> {
    let (version, offset) = action.data.as_deref().and_then(|data| data.split_once(':'))
        .ok_or(Error::Stale)?;
    if version.parse::<u64>().ok() != Some(doc.version) {
        return Err(Error::Stale);
    }
    let offset = offset.parse::<usize>().map_err(|_| Error::Stale)?;
    let document = roxmltree::Document::parse(&doc.text).map_err(|_| Error::Stale)?;
    let event = empty_events(&document).find(|event| event.attribute.start == offset)
        .ok_or(Error::Stale)?;
    let class = document.root_element().attribute((XAML_XMLNS, "Class")).ok_or(Error::Stale)?;
    let (namespace, class_name) = class.rsplit_once('.').unwrap_or(("", class));
    let project = host::project_of(&doc.path).ok_or(Error::Stale)?;
    let path = format!("{}.cs", doc.path);
    let open = host::open_editors().is_ok_and(|editors| {
        editors.iter().any(|editor| same_path(&editor.path, &path))
    });
    let source = if open {
        project.document(&path)?.text
    } else {
        project.read_file(&path)?
    };
    let (insert_at, indent) = class_body_start(&source, &path, namespace, class_name)
        .ok_or_else(|| Error::Failed(if chinese_ui() {
            format!("在配对的 C# 文件中找不到可编辑的 {class} 类。")
        } else {
            format!("Could not locate the body of {class} in the paired C# file.")
        }))?;

    let control_name: String = event.control_name.unwrap_or_default()
        .chars().filter(|character| is_cs_ident_char(*character)).collect();
    let base = format!("On{control_name}{}", event.name);
    let handler = std::iter::once(base.clone()).chain((2..).map(|index| format!("{base}{index}")))
        .find(|name| !source.split(|character| !is_cs_ident_char(character)).any(|word| word == name))
        .expect("finite source");
    let newline = if source.contains("\r\n") { "\r\n" } else { "\n" };
    let method = format!(
        "{newline}{indent}private void {handler}(object? sender, global::{} e){newline}{indent}{{{newline}{indent}}}{newline}",
        event.argument,
    );
    action.edits = vec![
        (doc.path.clone(), vec![TextEdit {
            range: range_for(&doc.text, event.value.start, event.value.end),
            text: handler,
        }]),
        (path, vec![TextEdit {
            range: range_for(&source, insert_at, insert_at),
            text: method,
        }]),
    ];
    action.data = None;
    Ok(action)
}

fn class_body_start(source: &str, path: &str, namespace: &str, class_name: &str) -> Option<(usize, String)> {
    let declared_namespace = source.lines().find_map(|line| {
        line.trim_start().strip_prefix("namespace ")
            .map(|tail| tail.split([';', '{']).next().unwrap_or_default().trim())
    }).unwrap_or_default();
    if declared_namespace != namespace {
        return None;
    }
    let declaration = find_csharp_type(source, path, class_name)?;
    let start = text::offset(source, declaration.range.end)?;
    let header_end = source[start..].find('{')? + start;
    if source[start..header_end].contains([';', '}', '"', '\'', '/']) {
        return None;
    }
    let line = source.lines().nth(declaration.range.start.line as usize)?;
    let leading = &line[..line.len() - line.trim_start().len()];
    let unit = if leading.contains('\t') { "\t" } else { "    " };
    Some((header_end + 1, format!("{leading}{unit}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    #[test]
    fn generated_handler_updates_the_attribute_and_the_paired_class() {
        let host = MockHost::install();
        let code_path = "/project/Main.axaml.cs";
        let code = "namespace Demo;\r\npublic partial class Main : Window\r\n{\r\n    void OnSearchLostFocus() {}\r\n}\r\n";
        host.add_file(code_path, code);
        let source = r#"<Window xmlns="https://github.com/avaloniaui"
            xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml" x:Class="Demo.Main">
            <TextBox x:Name="Search" LostFocus=""/>
        </Window>"#;
        let mut doc = Document {
            path: "/project/Main.axaml".into(), text: source.into(), language: "axaml".into(), version: 1,
        };
        let caret = text::position(source, source.find("LostFocus=\"\"").unwrap() + "LostFocus=\"".len());
        let selection = Range::new(caret, caret);
        let item = action(&doc, selection).unwrap();
        let resolved = resolve(&doc, item.clone()).unwrap();
        assert_eq!(resolved.edits[0].1[0].range, selection);
        assert_eq!(resolved.edits[0].1[0].text, "OnSearchLostFocus2");
        assert_eq!(resolved.edits[1].0, code_path);
        assert_eq!(resolved.edits[1].1[0].range.start, text::position(code, code.find('{').unwrap() + 1));
        assert!(resolved.edits[1].1[0].text.contains(
            "private void OnSearchLostFocus2(object? sender, global::Avalonia.Input.FocusChangedEventArgs e)\r\n"
        ));
        doc.version += 1;
        assert!(matches!(resolve(&doc, item), Err(Error::Stale)));
    }
}
