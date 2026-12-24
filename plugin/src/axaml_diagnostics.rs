use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use openidea_plugin::{Diagnostic, Severity};
use roxmltree::{Document, Error, TextPos};

use crate::range_for;

const AVALONIA_NS: &str = "https://github.com/avaloniaui";
const XAML_NS: &str = "http://schemas.microsoft.com/winfx/2006/xaml";

type ControlSchema = HashMap<String, HashMap<String, String>>;
static SCHEMA: OnceLock<ControlSchema> = OnceLock::new();

/// Parses the embedded schema once so the first completion or diagnostics call
/// does not pay the JSON parse cost inside the editor-provider budget.
pub(super) fn warm_schema() {
    let _ = schema();
}

fn schema() -> &'static ControlSchema {
    SCHEMA.get_or_init(|| {
        serde_json::from_str(include_str!("axaml-schema.json")).expect("bundled Avalonia schema")
    })
}

pub(super) fn control_members(control: &str) -> Option<&'static HashMap<String, String>> {
    schema().get(control)
}

/// Attribute name -> enum/boolean rule collected across every control in the
/// schema (only rules that are identical on all controls). This lets value
/// completion suggest standard Avalonia enum values on custom or third-party
/// controls that are not in the schema themselves.
static ATTRIBUTE_RULES: OnceLock<HashMap<String, String>> = OnceLock::new();

pub(super) fn universal_value_rule(attribute: &str) -> Option<String> {
    let rules = ATTRIBUTE_RULES.get_or_init(|| {
        let mut rules: HashMap<String, String> = HashMap::new();
        let mut conflicts: HashSet<String> = HashSet::new();
        for members in schema().values() {
            for (name, rule) in members {
                // Enum, flags and boolean rules list their choices with `|`.
                if !rule.contains('|') || rule.starts_with("#event:") {
                    continue;
                }
                match rules.get(name) {
                    Some(existing) if existing != rule => {
                        conflicts.insert(name.clone());
                    }
                    Some(_) => {}
                    None => {
                        rules.insert(name.clone(), rule.clone());
                    }
                }
            }
        }
        rules.retain(|name, _| !conflicts.contains(name));
        rules
    });
    rules.get(attribute).cloned()
}

pub(super) fn check(source: &str, chinese: bool) -> Vec<Diagnostic> {
    if source.trim_start_matches('\u{feff}').trim().is_empty() {
        return Vec::new();
    }
    let document = match Document::parse(source) {
        Ok(document) => document,
        Err(error) => return vec![syntax_error(source, error, chinese)],
    };
    let mut diagnostics = Vec::new();
    for node in document
        .descendants()
        .filter(|node| node.is_element() && node.tag_name().namespace() == Some(AVALONIA_NS))
    {
        let control = node.tag_name().name();
        let properties = control_members(control);
        for attribute in node.attributes() {
            let name = attribute.name();
            let rule = match attribute.namespace() {
                Some(XAML_NS) if name == "CompileBindings" => "True|False",
                Some(_) => continue,
                None if name.contains('.') => {
                    let Some(rule) = attached_rule(name) else {
                        continue;
                    };
                    rule
                }
                None => {
                    let Some(properties) = properties else {
                        continue;
                    };
                    let Some(rule) = properties.get(name) else {
                        let span = attribute.range_qname();
                        let message = if chinese {
                            format!("`{control}` 上找不到属性或事件 `{name}`。")
                        } else {
                            format!("`{control}` has no property or event named `{name}`.")
                        };
                        diagnostics.push(
                            Diagnostic::new(
                                range_for(source, span.start, span.end),
                                Severity::Error,
                                message,
                            )
                            .code("AVXAML101"),
                        );
                        if diagnostics.len() >= 40 {
                            return diagnostics;
                        }
                        continue;
                    };
                    rule.as_str()
                }
            };
            let value = attribute.value().trim();
            if let Some(expected) = invalid_literal(name, rule, value, chinese) {
                let span = attribute.range_value();
                let span = if span.is_empty() {
                    attribute.range_qname()
                } else {
                    span
                };
                let message = if chinese {
                    format!("`{name}` 的值 `{value}` 无效。应为：{expected}。")
                } else {
                    format!("Invalid value `{value}` for `{name}`. Expected: {expected}.")
                };
                diagnostics.push(
                    Diagnostic::new(
                        range_for(source, span.start, span.end),
                        Severity::Error,
                        message,
                    )
                    .code("AVXAML102"),
                );
                if diagnostics.len() >= 40 {
                    return diagnostics;
                }
            }
        }
    }
    if diagnostics.is_empty() {
        diagnostics.extend(crate::xaml_events::diagnostics(source, &document, chinese));
    }
    diagnostics
}

fn attached_rule(name: &str) -> Option<&'static str> {
    match name {
        "Grid.Row" | "Grid.Column" | "Grid.RowSpan" | "Grid.ColumnSpan" => Some("#integer"),
        "Canvas.Left" | "Canvas.Top" | "Canvas.Right" | "Canvas.Bottom" => Some("#number"),
        "DockPanel.Dock" => Some("Left|Top|Right|Bottom"),
        "ScrollViewer.HorizontalScrollBarVisibility"
        | "ScrollViewer.VerticalScrollBarVisibility" => Some("Disabled|Auto|Hidden|Visible"),
        _ => None,
    }
}

fn invalid_literal(name: &str, rule: &str, value: &str, chinese: bool) -> Option<String> {
    if rule.starts_with("#event:") {
        return None;
    }
    if rule.is_empty() || (value.starts_with('{') && !value.starts_with("{}")) {
        return None;
    }
    match rule {
        "#integer" => value
            .parse::<i32>()
            .is_err()
            .then(|| if chinese { "整数" } else { "an integer" }.into()),
        "#number" => {
            if matches!(name, "Width" | "Height") && value.eq_ignore_ascii_case("Auto") {
                return None;
            }
            value
                .parse::<f64>()
                .is_err()
                .then(|| if chinese { "数字" } else { "a number" }.into())
        }
        "True|False" => (!value.eq_ignore_ascii_case("true")
            && !value.eq_ignore_ascii_case("false"))
        .then(|| "True / False".into()),
        options => (!options
            .split('|')
            .any(|option| value.eq_ignore_ascii_case(option))
            && value.parse::<i64>().is_err())
        .then(|| options.replace('|', " / ")),
    }
}

fn byte_position(source: &str, pos: TextPos) -> usize {
    let start = source
        .split_inclusive('\n')
        .take(pos.row.saturating_sub(1) as usize)
        .map(str::len)
        .sum::<usize>();
    let line = source[start..].split('\n').next().unwrap_or_default();
    start
        + line
            .char_indices()
            .nth(pos.col.saturating_sub(1) as usize)
            .map_or(line.len(), |(index, _)| index)
}

fn syntax_error(source: &str, error: Error, chinese: bool) -> Diagnostic {
    let at_eof = matches!(
        error,
        Error::UnclosedRootNode | Error::UnexpectedEndOfStream
    );
    let mut start = if at_eof {
        source.trim_end().len()
    } else {
        byte_position(source, error.pos())
    };
    if start == source.len() || at_eof {
        start = source[..start].rfind('<').unwrap_or(0);
    }
    let fragment = &source[start..];
    let width = fragment.strip_prefix('<').map_or_else(
        || fragment.chars().next().map_or(0, char::len_utf8),
        |tag| {
            1 + tag
                .find(|character: char| character.is_whitespace() || character == '>')
                .unwrap_or(tag.len())
        },
    );
    let message = if chinese {
        match &error {
            Error::UnexpectedCloseTag(expected, actual, _) => {
                format!("标签未正确闭合：应为 `</{expected}>`，但找到了 `</{actual}>`。")
            }
            Error::UnclosedRootNode | Error::UnexpectedEndOfStream => {
                "标签或属性未闭合，请检查结束标签及引号。".into()
            }
            Error::DuplicatedAttribute(name, _) => format!("属性 `{name}` 重复声明。"),
            Error::UnknownNamespace(prefix, _) => format!("未声明 XML 命名空间前缀 `{prefix}`。"),
            _ => format!("AXAML 语法错误：{error}"),
        }
    } else {
        error.to_string()
    };
    Diagnostic::new(
        range_for(source, start, start + width),
        Severity::Error,
        message,
    )
    .code("AVXAML100")
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::{Position, text};

    fn marked<'a>(source: &'a str, diagnostic: &Diagnostic) -> &'a str {
        let start = text::offset(source, diagnostic.range.start).unwrap();
        let end = text::offset(source, diagnostic.range.end).unwrap();
        &source[start..end]
    }

    #[test]
    fn reports_unclosed_and_mismatched_tags_in_both_languages() {
        let source = "<Grid>\r\n  <TextBlock>中文😀</Grid>";
        for chinese in [false, true] {
            let errors = check(source, chinese);
            assert_eq!(errors.len(), 1);
            assert_eq!(errors[0].severity, Severity::Error);
            assert!(errors[0].message.contains("TextBlock"));
            assert_eq!(errors[0].message.contains("未正确闭合"), chinese);
            assert_eq!(errors[0].range.start, Position::new(1, 17));
        }
        assert!(
            check("<Grid><TextBlock />", true)[0]
                .message
                .contains("未闭合")
        );
    }

    #[test]
    fn marks_property_names_and_values_without_needing_project_output() {
        let source = r#"<StackPanel xmlns="https://github.com/avaloniaui" HorizonalAlignment="Stretch" HorizontalAlignment="Middle" IsVisible="maybe" Spacing="wide" Grid.Row="two" />"#;
        let errors = check(source, false);
        assert_eq!(
            errors
                .iter()
                .map(|error| marked(source, error))
                .collect::<Vec<_>>(),
            ["HorizonalAlignment", "Middle", "maybe", "wide", "two"]
        );
        assert!(errors.iter().all(|error| error.severity == Severity::Error));
    }

    #[test]
    fn accepts_inherited_properties_bindings_events_and_extension_namespaces() {
        let source = r#"<Grid xmlns="https://github.com/avaloniaui" xmlns:local="using:MyApp" xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml" xmlns:d="http://schemas.microsoft.com/expression/blend/2008" x:Class="MyApp.Test" d:DesignWidth="640">
  <!-- <Button Width="not a number"> -->
  <Button Width="Auto" Content="中文😀" Click="OnClick" Classes.selected="{Binding Selected}" HorizontalAlignment="center" Grid.Row="1" />
  <local:Button NewProperty="42" Grid.Row="{Binding Row}" />
</Grid>"#;
        assert!(check(source, false).is_empty());
    }
}
