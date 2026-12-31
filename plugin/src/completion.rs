//! Providers: editor code completion, completion lists and code actions
//! for the Avalonia plugin.

use std::collections::HashSet;

use openidea_plugin::host;
use openidea_plugin::providers::{
    CompletionItem, CompletionKind, CompletionList, Document as EditorDocument, Providers,
};
use openidea_plugin::text;
use openidea_plugin::{Error, Location, NotificationLevel, Position, Project, Range};

use crate::Main;
use crate::{chinese_ui, join, range_for, word_prefix, xaml_events, xaml_values};

fn push_completion(
    items: &mut Vec<CompletionItem>,
    seen: &mut HashSet<String>,
    label: String,
    insert_text: String,
    kind: CompletionKind,
    detail: &str,
    documentation: &str,
    snippet: bool,
    replace: Range,
) {
    if !seen.insert(label.clone()) {
        return;
    }
    let mut item = CompletionItem::new(&label, kind);
    item.insert_text = insert_text;
    item.snippet = snippet;
    item.replace = Some(replace);
    item.detail = Some(detail.to_string());
    item.documentation = Some(documentation.to_string());
    items.push(item);
}

/// OpenIDEA's Editor › Code Completion defaults to matching the first letter's
/// case. Supply a `filterText` whose prefix has the exact case the user typed,
/// so plugin-provided AXAML members complete case-insensitively.
pub(super) fn case_matching_filter(label: &str, typed: &str) -> Option<String> {
    if typed.is_empty() || label.starts_with(typed) {
        return None;
    }
    let mut label_chars = label.chars();
    for typed_char in typed.chars() {
        let Some(label_char) = label_chars.next() else {
            return None;
        };
        if label_char.to_lowercase().ne(typed_char.to_lowercase()) {
            return None;
        }
    }
    let rest: String = label.chars().skip(typed.chars().count()).collect();
    Some(format!("{typed}{rest}"))
}

pub(super) fn xaml_data_type(text: &str) -> Option<String> {
    for line in text.lines() {
        let Some(i) = line.find("x:DataType=") else {
            continue;
        };
        let rest = &line[i + "x:DataType=".len()..];
        let Some(quote) = rest.chars().next() else {
            continue;
        };
        if quote != '"' && quote != '\'' {
            continue;
        }
        let rest = &rest[quote.len_utf8()..];
        let end = rest.find(quote).unwrap_or(rest.len());
        let value = rest[..end].trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

pub(super) fn simple_type_name(value: &str) -> String {
    let after_prefix = value.rsplit(':').next().unwrap_or(value);
    after_prefix
        .rsplit('.')
        .next()
        .unwrap_or(after_prefix)
        .to_string()
}

/// Adds `[editor.completion] matchCase = false` to a project settings file,
/// preserving comments and every other key. Returns `None` when unchanged.
fn with_case_insensitive_completion(existing: &str) -> Option<String> {
    let mut doc: toml_edit::DocumentMut = if existing.trim().is_empty() {
        toml_edit::DocumentMut::new()
    } else {
        existing.parse().ok()?
    };
    let current = doc
        .get("editor")
        .and_then(|item| item.get("completion"))
        .and_then(|item| item.get("matchCase"))
        .and_then(|item| item.as_bool());
    if current == Some(false) {
        return None;
    }
    let editor_item = doc.entry("editor").or_insert_with(|| {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        toml_edit::Item::Table(table)
    });
    let editor = editor_item.as_table_mut()?;
    let completion_item = editor.entry("completion").or_insert_with(|| {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        toml_edit::Item::Table(table)
    });
    let completion = completion_item.as_table_mut()?;
    completion["matchCase"] = toml_edit::value(false);
    Some(doc.to_string())
}

/// Applies the case-insensitive completion preference to an Avalonia project's
/// `.openidea/settings.toml`. Returns the changed settings path.
pub(super) fn apply_case_insensitive_completion(project: &Project) -> Option<String> {
    let root = project.root().ok()?;
    let csprojs = project.find_files("**/*.csproj", 30).ok()?;
    let is_avalonia = csprojs.iter().any(|path| {
        project
            .read_file(path)
            .map(|text| text.contains("Avalonia"))
            .unwrap_or(false)
    });
    if !is_avalonia {
        return None;
    }
    let settings_path = join(&root, ".openidea/settings.toml");
    let existing = project.read_file(&settings_path).unwrap_or_default();
    let updated = with_case_insensitive_completion(&existing)?;
    project.write_file(&settings_path, &updated).ok()?;
    Some(settings_path)
}

pub(super) fn apply_case_insensitive_completion_to_open_projects() {
    let mut changed = Vec::new();
    if let Ok(projects) = host::projects() {
        for project in projects {
            if let Some(path) = apply_case_insensitive_completion(&project) {
                changed.push(path);
            }
        }
    }
    if !changed.is_empty() {
        let chinese = chinese_ui();
        let body = if chinese {
            format!(
                "已为 Avalonia 项目开启不区分大小写的代码补全（.openidea/settings.toml 中 editor.completion.matchCase = false）：\n{}",
                changed.join("\n")
            )
        } else {
            format!(
                "Enabled case-insensitive code completion for the Avalonia project (.openidea/settings.toml: editor.completion.matchCase = false):\n{}",
                changed.join("\n")
            )
        };
        host::notify(NotificationLevel::Info, "Avalonia", &body);
    }
}

impl Main {
    fn csharp_completion(&mut self, doc: &EditorDocument, at: Position) -> Vec<CompletionItem> {
        let Some(offset) = text::offset(&doc.text, at) else {
            return Vec::new();
        };
        let (start, prefix) = word_prefix(&doc.text, offset);
        let replace = range_for(&doc.text, start, offset);
        let line_start = doc.text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let line_prefix = &doc.text[line_start..offset];
        let lower_prefix = prefix.to_ascii_lowercase();
        let mut items = Vec::new();
        let mut seen = HashSet::new();

        let inside_attribute = line_prefix
            .rfind('[')
            .is_some_and(|i| !line_prefix[i + 1..].contains(']'));
        let after_nameof = line_prefix
            .rfind("nameof(")
            .is_some_and(|i| !line_prefix[i..].contains(')'));
        let after_hook = line_prefix.to_ascii_lowercase().contains("partial void on");

        if inside_attribute
            || lower_prefix.starts_with("obs")
            || lower_prefix.starts_with("rel")
            || lower_prefix.starts_with("not")
        {
            let wrap = !inside_attribute;
            let attributes = [
                (
                    "ObservableProperty",
                    "ObservableProperty",
                    "Generate a public property with change notification",
                    "Place on a lowerCamel field in a partial ObservableObject/ObservableValidator. Generates `Name`, `OnNameChanging` and `OnNameChanged`.",
                ),
                (
                    "RelayCommand",
                    "RelayCommand",
                    "Generate an IRelayCommand property",
                    "Place on a method in a partial class. `SaveAsync` becomes `SaveCommand`; `OnSave` becomes `SaveCommand`.",
                ),
                (
                    "NotifyPropertyChangedFor(nameof($1))",
                    "NotifyPropertyChangedFor(nameof($1))",
                    "Notify dependent properties",
                    "Raises PropertyChanged for another property whenever this generated property changes.",
                ),
                (
                    "NotifyCanExecuteChangedFor(nameof($1Command))",
                    "NotifyCanExecuteChangedFor(nameof($1Command))",
                    "Refresh a generated command",
                    "Calls `NotifyCanExecuteChanged()` on the named generated command when this property changes.",
                ),
                (
                    "NotifyDataErrorInfo",
                    "NotifyDataErrorInfo",
                    "Validate the generated property",
                    "Requires ObservableValidator. Runs validation attributes when the generated property changes.",
                ),
            ];
            for (label, insert, detail, documentation) in attributes {
                let insert_text = if wrap {
                    format!("[{insert}]")
                } else {
                    insert.to_string()
                };
                push_completion(
                    &mut items,
                    &mut seen,
                    label.to_string(),
                    insert_text,
                    CompletionKind::Snippet,
                    detail,
                    documentation,
                    insert.contains('$'),
                    replace,
                );
            }
        }

        let symbols = self.update_mvvm_cache(doc);
        if after_nameof || after_hook || !prefix.is_empty() {
            for member in symbols.properties.iter().chain(symbols.commands.iter()) {
                let insert_text = if after_hook && member.name.starts_with("On") {
                    format!("{}($1 value)\n{{\n    $0\n}}", member.name)
                } else {
                    member.name.clone()
                };
                let kind = if member.is_command {
                    CompletionKind::Property
                } else if member.name.starts_with("On") {
                    CompletionKind::Method
                } else {
                    CompletionKind::Property
                };
                push_completion(
                    &mut items,
                    &mut seen,
                    member.name.clone(),
                    insert_text,
                    kind,
                    &member.detail,
                    "Generated by the CommunityToolkit.Mvvm source generators in this file.",
                    after_hook,
                    replace,
                );
            }
            for member in &symbols.hooks {
                let insert_text = if after_hook {
                    format!("{}($1 value)\n{{\n    $0\n}}", member.name)
                } else {
                    member.name.clone()
                };
                push_completion(
                    &mut items,
                    &mut seen,
                    member.name.clone(),
                    insert_text,
                    CompletionKind::Method,
                    &member.detail,
                    "Implement this partial method to run code when the generated property changes.",
                    after_hook,
                    replace,
                );
            }
            if after_nameof {
                for name in symbols.can_execute.iter().chain(symbols.methods.iter()) {
                    push_completion(
                        &mut items,
                        &mut seen,
                        name.clone(),
                        name.clone(),
                        CompletionKind::Method,
                        "Member in this view model",
                        "Uses a member declared in this file.",
                        false,
                        replace,
                    );
                }
            }
        }

        let extensions = [
            (
                "NotifyCanExecuteChanged()",
                "IRelayCommand extension method",
                "Invalidates CanExecute so Avalonia re-evaluates the command's enabled state.",
            ),
            (
                "Cancel()",
                "IAsyncRelayCommand.Cancel",
                "Requests cancellation of a running async command generated by [RelayCommand].",
            ),
            (
                "ExecuteAsync($1)",
                "IAsyncRelayCommand.ExecuteAsync",
                "Executes an async command and returns its Task.",
            ),
        ];
        for (label, detail, documentation) in extensions {
            if prefix.is_empty() || label.to_ascii_lowercase().starts_with(&lower_prefix) {
                push_completion(
                    &mut items,
                    &mut seen,
                    label.to_string(),
                    label.to_string(),
                    CompletionKind::Method,
                    detail,
                    documentation,
                    label.contains('$'),
                    replace,
                );
            }
        }
        items
    }

    pub(super) fn axaml_completion(
        &mut self,
        doc: &EditorDocument,
        at: Position,
    ) -> Vec<CompletionItem> {
        let Some(offset) = text::offset(&doc.text, at) else {
            return Vec::new();
        };
        if let Some(items) = xaml_values::complete(&doc.text, offset) {
            return items;
        }
        let attribute_items = xaml_values::complete_attributes(&doc.text, offset);
        if !attribute_items.is_empty() {
            return attribute_items;
        }
        let (start, prefix) = word_prefix(&doc.text, offset);
        let replace = range_for(&doc.text, start, offset);
        let line_start = doc.text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let line_prefix = &doc.text[line_start..offset];
        let lower_prefix = prefix.to_ascii_lowercase();
        let line_lower = line_prefix.to_ascii_lowercase();
        let binding_start = [
            "{binding",
            "{compiledbinding",
            "{reflectionbinding",
            "{x:bind",
        ]
        .iter()
        .filter_map(|marker| line_lower.rfind(marker))
        .max();
        let in_binding = binding_start.is_some_and(|i| !line_prefix[i..].contains('}'));
        let command_attribute = line_lower.contains("command=") || lower_prefix.starts_with("command");
        let button_snippet = doc.text[..start].ends_with('<')
            && "button".starts_with(&lower_prefix);
        if !in_binding && !command_attribute && !button_snippet {
            return Vec::new();
        }
        if in_binding || command_attribute {
            self.ensure_mvvm_cache(doc);
        }
        let mut members = self.cached_mvvm_members();
        let mut items = Vec::new();
        let mut seen = HashSet::new();

        if in_binding {
            for member in members.filter(|member| {
                member.name.to_ascii_lowercase().starts_with(&lower_prefix)
            }).take(100) {
                push_completion(
                    &mut items,
                    &mut seen,
                    member.name.clone(),
                    member.name.clone(),
                    CompletionKind::Property,
                    &member.detail,
                    "Generated or declared in a ViewModel of this project.",
                    false,
                    replace,
                );
            }
        } else {
            if command_attribute {
                for member in self.cached_mvvm_members().filter(|member| member.is_command).take(100) {
                    let insert = format!("Command=\"{{Binding {}}}\"", member.name);
                    push_completion(
                        &mut items,
                        &mut seen,
                        insert.clone(),
                        insert,
                        CompletionKind::Snippet,
                        &member.detail,
                        "Binds a control to a generated CommunityToolkit.Mvvm command.",
                        false,
                        replace,
                    );
                }
            }
            if button_snippet {
                let default_command = members
                    .find(|m| m.is_command)
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| "SaveCommand".to_string());
                let insert =
                    format!("<Button Content=\"$2\" Command=\"{{Binding {default_command}}}\" />");
                push_completion(
                    &mut items,
                    &mut seen,
                    "Avalonia Button with generated command".to_string(),
                    insert,
                    CompletionKind::Snippet,
                    "Button bound to a generated command",
                    "Inserts an Avalonia Button bound to a Toolkit.MVVM command property.",
                    true,
                    replace,
                );
            }
        }
        for item in &mut items {
            let filter_label = if item.label == "Avalonia Button with generated command" {
                "Button"
            } else {
                &item.label
            };
            item.filter_text = case_matching_filter(filter_label, prefix);
        }
        items
    }
}

impl Providers for Main {
    fn completion(
        &mut self,
        doc: &EditorDocument,
        at: Position,
        _trigger: Option<&str>,
    ) -> Vec<CompletionItem> {
        self.observe_document_version(&doc.path, doc.version);
        match doc.language.as_str() {
            "csharp" | "cs" => self.csharp_completion(doc, at),
            "axaml" | "xaml" => self.axaml_completion(doc, at),
            _ => Vec::new(),
        }
    }

    fn completion_list(
        &mut self,
        doc: &EditorDocument,
        at: Position,
        trigger: Option<&str>,
    ) -> CompletionList {
        let items = self.completion(doc, at, trigger);
        // Attribute names and enum/boolean values are provided completely by
        // this plugin. Saying so lets the host skip the slower language-server
        // round-trip for the following keystrokes in the same word.
        let dynamic = matches!(doc.language.as_str(), "axaml" | "xaml")
            && !items.is_empty()
            && text::offset(&doc.text, at).is_some_and(|offset| {
                xaml_values::complete(&doc.text, offset).is_some()
                    || xaml_values::is_attribute_name(&doc.text, offset)
            });
        CompletionList { items, incomplete: dynamic }
    }

    fn code_actions(&mut self, doc: &EditorDocument, selection: Range) -> Vec<openidea_plugin::providers::CodeAction> {
        self.observe_document_version(&doc.path, doc.version);
        if !matches!(doc.language.as_str(), "axaml" | "xaml") {
            return Vec::new();
        }
        xaml_events::action(doc, selection).into_iter().collect()
    }

    fn resolve_code_action(
        &mut self, doc: &EditorDocument, action: openidea_plugin::providers::CodeAction,
    ) -> Result<openidea_plugin::providers::CodeAction, Error> {
        self.observe_document_version(&doc.path, doc.version);
        xaml_events::resolve(doc, action)
    }

    fn definition(&mut self, doc: &EditorDocument, at: Position) -> Vec<Location> {
        self.observe_document_version(&doc.path, doc.version);
        match doc.language.as_str() {
            "axaml" | "xaml" => self.axaml_definition(doc, at),
            "csharp" | "cs" => self.decompiled_definition(doc, at).into_iter().collect(),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_filter_works_regardless_of_case() {
        assert_eq!(
            case_matching_filter("OpenWebUrlCommand", "open"),
            Some("openWebUrlCommand".into())
        );
        assert_eq!(
            case_matching_filter("OpenWebUrlCommand", "OPEN"),
            Some("OPENWebUrlCommand".into())
        );
        assert_eq!(case_matching_filter("OpenWebUrlCommand", "Open"), None);
        assert_eq!(case_matching_filter("Button", "bu"), Some("button".into()));
        assert_eq!(case_matching_filter("Button", "buX"), None);
        assert_eq!(case_matching_filter("Button", ""), None);
    }

    #[test]
    fn provider_completes_axaml_literal_values() {
        let source = "<StackPanel HorizontalAlignment=\"cen\" />";
        let doc = EditorDocument {
            path: "/project/Example.axaml".into(),
            language: "axaml".into(),
            version: 1,
            text: source.into(),
        };
        let at = text::position(source, source.find("cen").unwrap() + "cen".len());
        let items = Main::default().completion(&doc, at, None);
        let center = items.iter().find(|item| item.label == "Center").unwrap();
        assert_eq!(center.filter_text.as_deref(), Some("center"));
        assert_eq!(center.insert_text, "Center");
    }

    #[test]
    fn updates_project_settings_for_case_insensitive_completion() {
        let fresh = with_case_insensitive_completion("").expect("fresh settings");
        assert!(fresh.contains("[editor.completion]"), "{fresh}");
        assert!(fresh.contains("matchCase = false"), "{fresh}");
        assert_eq!(with_case_insensitive_completion(&fresh), None);

        let existing = "[languages.python]\ninterpreter = \"python\"\n\n# keep me\n[editor.completion]\nsortAlphabetically = true\n";
        let updated = with_case_insensitive_completion(existing).expect("update");
        assert!(updated.contains("sortAlphabetically = true"), "{updated}");
        assert!(updated.contains("matchCase = false"), "{updated}");
        assert!(updated.contains("# keep me"), "{updated}");
        assert!(updated.contains("interpreter = \"python\""), "{updated}");

        let on =
            with_case_insensitive_completion("[editor.completion]\nmatchCase = true\n").unwrap();
        assert!(on.contains("matchCase = false"), "{on}");
        assert!(!on.contains("matchCase = true"), "{on}");
    }
}
