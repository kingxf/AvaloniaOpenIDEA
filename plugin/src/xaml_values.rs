use openidea_plugin::providers::{CompletionItem, CompletionKind};

use crate::{
    axaml_diagnostics::{control_members, universal_value_rule},
    completion::case_matching_filter,
    range_for,
};

pub(super) fn complete(source: &str, caret: usize) -> Option<Vec<CompletionItem>> {
    let AttributeContext::Value { control, attribute, start, end } = attribute_at(source, caret)? else {
        return None;
    };
    let (value_type, values) = property_values(control, attribute)?;
    let raw = &source[start..end];
    let value = raw.trim();
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return None;
    }
    let prefix = source[start..caret].trim();
    let value_start = if value.is_empty() {
        caret
    } else {
        start + raw.len() - raw.trim_start().len()
    };
    let replace = range_for(source, value_start, value_start + value.len());
    let kind = if value_type == "Boolean" {
        CompletionKind::Value
    } else {
        CompletionKind::EnumMember
    };
    Some(
        values
            .iter()
            .map(|label| {
                let mut item = CompletionItem::new(label, kind);
                item.detail = Some(value_type.clone());
                item.replace = Some(replace);
                item.filter_text = case_matching_filter(label, prefix);
                item
            })
            .collect(),
    )
}

fn property_values(control: &str, attribute: &str) -> Option<(String, Vec<String>)> {
    if let Some((kind, values)) = values_for_attribute(attribute) {
        return Some((kind.to_string(), values.iter().map(|value| (*value).to_string()).collect()));
    }
    // Third-party tags are often prefixed (`u:Button`); the local name still
    // matches the standard control schema for inherited enum properties.
    let control = control.rsplit(':').next().unwrap_or(control);
    if let Some(rule) = control_members(control).and_then(|members| members.get(attribute)) {
        if let Some((first, _)) = rule.split_once('|') {
            let kind = if first == "True" { "Boolean" } else { "Enum" };
            return Some((
                kind.to_string(),
                rule.split('|').map(str::to_string).collect(),
            ));
        }
    }
    // Custom/unknown controls: fall back to the universal enum/boolean rule for
    // this attribute name, so standard values still appear without axsg-lsp.
    let rule = universal_value_rule(attribute)?;
    let first = rule.split('|').next().unwrap_or_default();
    let kind = if first == "True" { "Boolean" } else { "Enum" };
    Some((kind.to_string(), rule.split('|').map(str::to_string).collect()))
}

pub(super) fn is_attribute_value(source: &str, caret: usize) -> bool {
    matches!(attribute_at(source, caret), Some(AttributeContext::Value { .. }))
}

/// True when the caret is on an attribute name inside a start tag.
pub(super) fn is_attribute_name(source: &str, caret: usize) -> bool {
    matches!(attribute_at(source, caret), Some(AttributeContext::Name { .. }))
}

pub(super) fn complete_attributes(source: &str, caret: usize) -> Vec<CompletionItem> {
    let Some(AttributeContext::Name { control, start, end, used, has_equals }) = attribute_at(source, caret) else {
        return Vec::new();
    };
    let prefix = &source[start..caret];
    let replace = Some(range_for(source, start, end));
    let mut items = Vec::new();
    if let Some(members) = control_members(control) {
        for (name, rule) in members {
            if used.contains(&name.as_str())
                || !name.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            {
                continue;
            }
            if rule.starts_with("#event:") {
                let mut item = CompletionItem::new(name, CompletionKind::Event);
                item.replace = replace;
                item.filter_text = case_matching_filter(name, prefix);
                if !has_equals {
                    item.insert_text = format!("{name}=\"$0\"");
                    item.snippet = true;
                }
                items.push(item);
            } else {
                if is_read_only_property(name) {
                    continue;
                }
                let mut item = CompletionItem::new(name, CompletionKind::Property);
                item.detail = property_detail(rule);
                item.replace = replace;
                item.filter_text = case_matching_filter(name, prefix);
                if !has_equals {
                    item.insert_text = format!("{name}=\"$0\"");
                    item.snippet = true;
                }
                items.push(item);
            }
        }
    } else if prefix.is_empty() {
        return Vec::new();
    }
    for &(name, rule) in attached_properties() {
        if used.contains(&name) || !name.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix)) {
            continue;
        }
        let mut item = CompletionItem::new(name, CompletionKind::Property);
        item.detail = property_detail(rule);
        item.replace = replace;
        item.filter_text = case_matching_filter(name, prefix);
        if !has_equals {
            item.insert_text = format!("{name}=\"$0\"");
            item.snippet = true;
        }
        items.push(item);
    }
    items.sort_by(|left, right| left.label.cmp(&right.label));
    items
}

/// Properties that are runtime state or visual-tree internals rather than
/// useful XAML attributes; keep them out of completion (diagnostics still use
/// the full schema).
fn is_read_only_property(name: &str) -> bool {
    matches!(
        name,
        "ActualThemeVariant"
            | "Bounds"
            | "DesiredSize"
            | "Dispatcher"
            | "IsArrangeValid"
            | "IsEffectivelyEnabled"
            | "IsEffectivelyVisible"
            | "IsFocused"
            | "IsInitialized"
            | "IsKeyboardFocusWithin"
            | "IsLoaded"
            | "IsMeasureValid"
            | "IsPointerOver"
            | "IsPressed"
            | "Parent"
            | "Presenter"
            | "TemplatedParent"
    )
}

fn property_detail(rule: &str) -> Option<String> {
    let detail = match rule {
        "" => return None,
        "#number" => "Number",
        "#integer" => "Integer",
        "True|False" => "Boolean",
        _ => "Enum",
    };
    Some(detail.to_string())
}

/// Common attached attributes, offered for controls whose schema does not list
/// them (attached properties are declared on Grid/Canvas/DockPanel/ScrollViewer).
fn attached_properties() -> &'static [(&'static str, &'static str)] {
    &[
        ("Grid.Row", "#integer"),
        ("Grid.Column", "#integer"),
        ("Grid.RowSpan", "#integer"),
        ("Grid.ColumnSpan", "#integer"),
        ("Canvas.Left", "#number"),
        ("Canvas.Top", "#number"),
        ("Canvas.Right", "#number"),
        ("Canvas.Bottom", "#number"),
        ("DockPanel.Dock", "Left|Top|Right|Bottom"),
        ("ScrollViewer.HorizontalScrollBarVisibility", "Disabled|Auto|Hidden|Visible"),
        ("ScrollViewer.VerticalScrollBarVisibility", "Disabled|Auto|Hidden|Visible"),
    ]
}

pub(super) fn values_for_attribute(attribute: &str) -> Option<(&'static str, &'static [&'static str])> {
    let values: (&str, &[&str]) = match attribute {
        "HorizontalAlignment" | "HorizontalContentAlignment" => (
            "HorizontalAlignment",
            &["Stretch", "Left", "Center", "Right"],
        ),
        "VerticalAlignment" | "VerticalContentAlignment" => {
            ("VerticalAlignment", &["Stretch", "Top", "Center", "Bottom"])
        }
        "Orientation" => ("Orientation", &["Horizontal", "Vertical"]),
        "DockPanel.Dock" => ("Dock", &["Left", "Top", "Right", "Bottom"]),
        "FlowDirection" => ("FlowDirection", &["LeftToRight", "RightToLeft"]),
        "HorizontalScrollBarVisibility"
        | "VerticalScrollBarVisibility"
        | "ScrollViewer.HorizontalScrollBarVisibility"
        | "ScrollViewer.VerticalScrollBarVisibility" => (
            "ScrollBarVisibility",
            &["Disabled", "Auto", "Hidden", "Visible"],
        ),
        "TextAlignment" => (
            "TextAlignment",
            &[
                "Left",
                "Center",
                "Right",
                "Start",
                "End",
                "DetectFromContent",
                "Justify",
            ],
        ),
        "TextWrapping" => ("TextWrapping", &["NoWrap", "Wrap", "WrapWithOverflow"]),
        "Stretch" => ("Stretch", &["None", "Fill", "Uniform", "UniformToFill"]),
        "StretchDirection" => ("StretchDirection", &["UpOnly", "DownOnly", "Both"]),
        "WindowState" => (
            "WindowState",
            &["Normal", "Minimized", "Maximized", "FullScreen"],
        ),
        "IsVisible" | "IsEnabled" | "IsHitTestVisible" | "Focusable" | "ClipToBounds"
        | "UseLayoutRounding" | "AcceptsReturn" | "AcceptsTab" | "IsReadOnly"
        | "x:CompileBindings" => ("Boolean", &["True", "False"]),
        _ => return None,
    };
    Some(values)
}

enum AttributeContext<'a> {
    Name { control: &'a str, start: usize, end: usize, used: Vec<&'a str>, has_equals: bool },
    Value { control: &'a str, attribute: &'a str, start: usize, end: usize },
}

fn attribute_at(source: &str, caret: usize) -> Option<AttributeContext<'_>> {
    let mut scan = 0;
    while let Some(open) = source
        .get(scan..)?
        .find('<')
        .map(|index| scan + index)
        .filter(|open| *open < caret)
    {
        let tag = &source[open + 1..];
        if let Some((prefix, suffix)) = [("!--", "-->"), ("![CDATA[", "]]>"), ("?", "?>")]
            .into_iter()
            .find(|(prefix, _)| tag.starts_with(prefix))
        {
            scan = open + 1 + prefix.len() + tag[prefix.len()..].find(suffix)? + suffix.len();
            continue;
        }

        let name = xml_name(tag);
        scan = open + 1 + name.len();
        if name.is_empty() {
            continue;
        }
        let mut used = Vec::new();
        while scan <= caret {
            let remaining = source[scan..].trim_start();
            let start = source.len() - remaining.len();
            let attribute = xml_name(remaining);
            let end = start + attribute.len();
            let after_name = source[end..].trim_start();
            if scan < caret && start > scan && caret <= end {
                return Some(AttributeContext::Name {
                    control: name,
                    start: start.min(caret),
                    end: if caret < start { caret } else { end },
                    used,
                    has_equals: caret >= start && after_name.starts_with('='),
                });
            }
            if attribute.is_empty() {
                scan = start;
                break;
            }
            scan = source.len() - after_name.len();
            let Some(after_equals) = after_name.strip_prefix('=') else {
                break;
            };
            let after_equals = after_equals.trim_start();
            scan = source.len() - after_equals.len();
            let Some(quote) = after_equals
                .chars()
                .next()
                .filter(|quote| matches!(quote, '\'' | '"'))
            else {
                break;
            };
            let start = scan + 1;
            let end = source[start..]
                .find([quote, '<'])
                .map_or(source.len(), |index| start + index);
            if (start..=end).contains(&caret) {
                return Some(AttributeContext::Value { control: name, attribute, start, end });
            }
            used.push(attribute);
            scan = if source[end..].starts_with(quote) {
                end + 1
            } else {
                end
            };
        }
    }
    None
}

fn xml_name(source: &str) -> &str {
    let end = source
        .find(|character: char| {
            !character.is_alphanumeric() && !matches!(character, '_' | ':' | '-' | '.')
        })
        .unwrap_or(source.len());
    &source[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::text;

    fn complete_at_marker(marked: &str) -> Option<Vec<CompletionItem>> {
        let caret = marked.find('|').unwrap();
        let source = marked.replacen('|', "", 1);
        complete(&source, caret)
    }

    #[test]
    fn offers_empty_alignment_values_on_a_multiline_tag() {
        let items = complete_at_marker("<StackPanel\n    HorizontalAlignment=\"|\" />").unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            ["Stretch", "Left", "Center", "Right"]
        );
        assert!(
            items
                .iter()
                .all(|item| item.kind == Some(CompletionKind::EnumMember))
        );
    }

    #[test]
    fn filters_mixed_case_and_replaces_the_full_value_without_quotes() {
        let marked = r#"<StackPanel Tag="a > b" HorizontalAlignment='cE|ntr' />"#;
        let items = complete_at_marker(marked).unwrap();
        let center = items.iter().find(|item| item.label == "Center").unwrap();
        assert_eq!(center.filter_text.as_deref(), Some("cEnter"));
        assert_eq!(center.insert_text, "Center");
        let source = marked.replace('|', "");
        let range = center.replace.unwrap();
        assert_eq!(
            &source[text::offset(&source, range.start).unwrap()
                ..text::offset(&source, range.end).unwrap()],
            "cEntr"
        );
    }

    #[test]
    fn supports_boolean_attached_and_unclosed_values() {
        assert!(
            complete_at_marker("<StackPanel IsEnabled=\"f|")
                .unwrap()
                .iter()
                .any(|item| item.label == "False")
        );
        let items =
            complete_at_marker("<ListBox ScrollViewer.VerticalScrollBarVisibility=\"|\" />")
                .unwrap();
        assert!(items.iter().any(|item| item.label == "Auto"));
    }

    #[test]
    fn offers_events_properties_and_waits_for_quotes_to_offer_property_values() {
        let source = "<TextBox los />";
        let caret = source.find("los").unwrap() + 3;
        let items = complete_attributes(source, caret);
        let focus = items.iter().find(|item| item.label == "LostFocus").unwrap();
        assert_eq!(focus.kind, Some(CompletionKind::Event));
        assert_eq!(focus.insert_text, "LostFocus=\"$0\"");

        let source = "<StackPanel horizontalalignment />";
        let caret = source.find("alignment").unwrap() + "alignment".len();
        let items = complete_attributes(source, caret);
        let property = items
            .iter()
            .find(|item| item.label == "HorizontalAlignment")
            .unwrap();
        assert_eq!(property.kind, Some(CompletionKind::Property));
        assert_eq!(property.insert_text, "HorizontalAlignment=\"$0\"");
        assert!(property.snippet);

        // Attached properties are offered too, while runtime-only state is not.
        let source = "<Button Grid.Ro />";
        let caret = source.find("Grid.Ro").unwrap() + "Grid.Ro".len();
        let items = complete_attributes(source, caret);
        assert!(items.iter().any(|item| item.label == "Grid.Row"));
        assert!(complete_attributes("<Button Bounds />", "<Button Bounds".len())
            .iter()
            .all(|item| item.label != "Bounds" && item.label != "ActualThemeVariant"));

        assert!(complete_at_marker("<Button ClickMode=| />").is_none());
        let items = complete_at_marker("<Button ClickMode=\"|\" />").unwrap();
        assert!(items.iter().any(|item| item.insert_text == "Press"));
    }

    #[test]
    fn offers_enum_values_for_custom_and_prefixed_controls() {
        let items = complete_at_marker(r#"<local:Widget FontWeight="Se|" />"#).unwrap();
        assert!(
            items.iter().any(|item| item.label == "SemiBold"),
            "universal Avalonia enum rules also cover custom controls"
        );
        let items = complete_at_marker(r#"<u:Button ClickMode="Pr|" />"#).unwrap();
        assert!(items.iter().any(|item| item.label == "Press"));
    }

    #[test]
    fn leaves_bindings_comments_other_attributes_and_text_to_existing_providers() {
        for marked in [
            r#"<StackPanel HorizontalAlignment="{Binding Align|}" />"#,
            r#"<!-- <StackPanel HorizontalAlignment="|" /> -->"#,
            r#"<![CDATA[<StackPanel HorizontalAlignment="|" />]]>"#,
            r#"<StackPanel HorizontalAlignment="Left" | />"#,
            r#"<TextBlock Text="HorizontalAlignment='|'" />"#,
            r#"<TextBlock>HorizontalAlignment="|"</TextBlock>"#,
        ] {
            assert!(complete_at_marker(marked).is_none(), "{marked}");
        }
    }
}
