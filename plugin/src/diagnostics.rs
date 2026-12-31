//! Document diagnostics: CommunityToolkit.Mvvm generator hints for C# files
//! and command-binding checks for AXAML files.

use std::collections::HashSet;

use openidea_plugin::providers::Document as EditorDocument;
use openidea_plugin::{Diagnostic, Severity};

use crate::Main;
use crate::axaml_diagnostics;
use crate::util::chinese_ui;
use crate::{find_range, line_range, range_for, scan_mvvm};

impl Main {
    pub(super) fn axaml_diagnostics(&mut self, doc: &EditorDocument) -> Vec<Diagnostic> {
        let chinese = chinese_ui();
        let mut out = axaml_diagnostics::check(&doc.text, chinese);
        if out.iter().any(|item| item.severity == Severity::Error) {
            return out;
        }
        if !doc.text.contains("Command=") {
            return out;
        }
        let members = self.cached_mvvm_members();
        let known: HashSet<&str> = members.map(|member| member.name.as_str()).collect();
        if known.is_empty() {
            return Vec::new();
        }
        let mut running = 0usize;
        for line_with_end in doc.text.split_inclusive('\n') {
            let line = line_with_end.trim_end_matches(['\n', '\r']);
            let line_start = running;
            running += line_with_end.len();
            let Some(cmd) = line.find("Command=") else {
                continue;
            };
            let rest = &line[cmd + "Command=".len()..];
            let Some(bind) = rest.find("{Binding") else {
                continue;
            };
            let after = &rest[bind + "{Binding".len()..];
            let expr = after.split(['}', ',']).next().unwrap_or("").trim();
            if expr.is_empty()
                || expr.contains('.')
                || expr.contains("ElementName")
                || expr.contains("StaticResource")
                || expr.contains("RelativeSource")
                || expr.contains("x:Static")
            {
                continue;
            }
            let leading = after.len() - after.trim_start().len();
            let expr_start =
                line_start + cmd + "Command=".len() + bind + "{Binding".len() + leading;
            let range = range_for(&doc.text, expr_start, expr_start + expr.len());
            if let Some(base) = expr.strip_suffix("Command") {
                if base.is_empty() || known.contains(expr) {
                    continue;
                }
                if known.contains(format!("{base}Command").as_str()) {
                    out.push(
                        Diagnostic::new(
                            range,
                            Severity::Warning,
                            if chinese { format!("未找到命令 `{expr}`，请绑定到 `{base}Command`。") } else { format!("No command named `{expr}` was found; bind to `{base}Command` instead.") },
                        )
                        .code("AVXAML001"),
                    );
                }
            } else if known.contains(format!("{expr}Command").as_str()) {
                out.push(
                    Diagnostic::new(
                        range,
                        Severity::Warning,
                        if chinese { format!("未找到命令 `{expr}`，Toolkit 生成的名称是 `{expr}Command`。") } else { format!("No command named `{expr}` was found; the Toolkit generates `{expr}Command`.") },
                    )
                    .code("AVXAML001"),
                );
            } else if !known.contains(expr) {
                out.push(
                    Diagnostic::new(
                        range,
                        Severity::Warning,
                        if chinese { format!("项目的 ViewModel 中未找到声明或生成的命令 `{expr}`。") } else { format!("No generated or declared command named `{expr}` was found in the project's ViewModels.") },
                    )
                    .code("AVXAML002"),
                );
            }
        }
        out
    }
}

pub(super) fn csharp_diagnostics(doc: &EditorDocument) -> Vec<Diagnostic> {
    let symbols = scan_mvvm(&doc.text);
    let mut out = Vec::new();

    if symbols.observable_attribute
        && !symbols.uses_component_model
        && !doc
            .text
            .contains("CommunityToolkit.Mvvm.ComponentModel.ObservableProperty")
    {
        out.push(
            Diagnostic::new(
                find_range(&doc.text, "[ObservableProperty"),
                Severity::Warning,
                "Add `using CommunityToolkit.Mvvm.ComponentModel;` for [ObservableProperty].",
            )
            .code("AVMVVM001"),
        );
    }
    if symbols.relay_attribute
        && !symbols.uses_input
        && !doc
            .text
            .contains("CommunityToolkit.Mvvm.Input.RelayCommand")
    {
        out.push(
            Diagnostic::new(
                find_range(&doc.text, "[RelayCommand"),
                Severity::Warning,
                "Add `using CommunityToolkit.Mvvm.Input;` for [RelayCommand].",
            )
            .code("AVMVVM002"),
        );
    }
    if (symbols.observable_attribute || symbols.relay_attribute) && !symbols.partial_type {
        out.push(
            Diagnostic::new(
                line_range(&doc.text, symbols.first_generator_line.unwrap_or(0)),
                Severity::Warning,
                "CommunityToolkit.Mvvm generators require a `partial` class. Add `partial` to the class declaration.",
            )
            .code("AVMVVM003"),
        );
    }
    for (line, field) in &symbols.field_naming {
        out.push(
            Diagnostic::new(
                line_range(&doc.text, *line),
                Severity::Hint,
                format!(
                    "The Toolkit expects lowerCamel, _lowerCamel or m_lowerCamel fields; `{field}` may generate an unexpected property name."
                ),
            )
            .code("AVMVVM004"),
        );
    }

    let mut known_members: HashSet<String> = HashSet::new();
    for member in symbols
        .properties
        .iter()
        .chain(symbols.commands.iter())
        .chain(symbols.hooks.iter())
    {
        known_members.insert(member.name.clone());
    }
    for method in &symbols.methods {
        known_members.insert(method.clone());
    }
    for can_execute in &symbols.can_execute {
        if !known_members.contains(can_execute) {
            out.push(
                Diagnostic::new(
                    find_range(&doc.text, can_execute),
                    Severity::Warning,
                    format!(
                        "`{can_execute}` is used as CanExecute but is not declared in this file."
                    ),
                )
                .code("AVMVVM005"),
            );
        }
    }

    let known_commands: HashSet<String> = symbols
        .commands
        .iter()
        .map(|m| m.name.clone())
        .chain(symbols.manual_commands.iter().cloned())
        .collect();
    for command in &symbols.notified_commands {
        if !known_commands.contains(command) {
            out.push(
                Diagnostic::new(
                    find_range(&doc.text, command),
                    Severity::Warning,
                    format!("`{command}` is not a generated or declared command in this file."),
                )
                .code("AVMVVM006"),
            );
        }
    }
    out
}
