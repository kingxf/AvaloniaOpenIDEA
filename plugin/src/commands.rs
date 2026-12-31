//! The Avalonia commands: `Avalonia: New Project` and the paired
//! `.axaml` / code-behind file creators, plus the body of `run_command`.
//! The thin `impl Plugin for Main` glue stays in lib.rs and delegates here.

use openidea_plugin::host;
use openidea_plugin::host::Command;
use openidea_plugin::{Error, Invocation, NotificationLevel, PickItem};

use crate::Main;
use crate::util::{
    dotnet_sdk_major, join, namespace_for_dir, paired_file_contents, project_key, tail,
    target_dir_from, validate_class_name,
};
use crate::{focused_axaml, preview_disabled_notice, preview_enabled};

impl Main {
    fn create_paired_files(
        &mut self,
        ctx: &Invocation,
        arg: Option<&str>,
        kind: &str,
    ) -> Result<Option<String>, Error> {
        let Some(project) = ctx.project() else {
            host::notify(
                NotificationLevel::Warning,
                "Avalonia",
                "Open a folder first, then add an Avalonia file from the Project view.",
            );
            return Ok(None);
        };
        let dir = target_dir_from(ctx, arg, &project)?;
        let namespace = namespace_for_dir(&project, &dir)?;
        let default_name = if kind == "Window" {
            "Window1"
        } else {
            "UserControl1"
        };
        let Some(input) = host::input(&format!("Avalonia: new {kind} name"), Some(default_name))?
        else {
            return Ok(None);
        };
        let mut name = input.trim();
        if let Some(stem) = name
            .strip_suffix(".axaml.cs")
            .or_else(|| name.strip_suffix(".axaml"))
        {
            name = stem;
        }
        validate_class_name(name)?;
        let name = name.to_string();

        let axaml_path = join(&dir, &format!("{name}.axaml"));
        let code_path = join(&dir, &format!("{name}.axaml.cs"));
        for path in [&axaml_path, &code_path] {
            if project.exists(path).unwrap_or(false) {
                return Err(Error::Failed(format!("{path} already exists.")));
            }
        }
        let (axaml, code_behind) = paired_file_contents(kind, &name, &namespace);
        project.write_file(&axaml_path, &axaml)?;
        project.write_file(&code_path, &code_behind)?;
        let _ = host::open_location(&axaml_path, 0, 0);
        host::notify(
            NotificationLevel::Info,
            "Avalonia files created",
            &format!("{axaml_path}\n{code_path}\nNamespace: {namespace}"),
        );
        Ok(None)
    }

    fn new_project(&mut self, ctx: &Invocation) -> Result<Option<String>, Error> {
        let Some(project) = ctx.project() else {
            host::notify(
                NotificationLevel::Warning,
                "Avalonia",
                "Open a folder first (File › Open), then run Avalonia: New Project again. The project is created inside the open folder.",
            );
            return Ok(None);
        };
        let Some(template) = host::pick(
            "Avalonia: choose a project template",
            &[
                PickItem::new("avalonia.mvvm", "Avalonia MVVM App")
                    .description("Recommended: views, view models and CommunityToolkit.Mvvm"),
                PickItem::new("avalonia.app", "Avalonia App")
                    .description("Minimal code-behind application"),
                PickItem::new("avalonia.xplat", "Avalonia Cross-Platform Solution")
                    .description("Desktop plus Android, iOS and browser heads"),
            ],
        )?
        else {
            return Ok(None);
        };
        let Some(name) = host::input("Avalonia: project name", Some("MyAvaloniaApp"))? else {
            return Ok(None);
        };
        let name = name.trim().to_string();
        if name.is_empty()
            || name.starts_with('.')
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            host::notify(
                NotificationLevel::Error,
                "Avalonia",
                "Use a project name made of letters, digits, '_', '-' or '.' (no spaces or path separators).",
            );
            return Ok(None);
        }
        let root = project.root()?;
        let task = host::begin_task("Creating Avalonia project", false);

        let list = host::run_command(
            &Command::new("dotnet").args(["new", "list", "avalonia"]),
            Some(&project),
            None,
        );
        let installed = list
            .map(|o| o.stdout.to_ascii_lowercase().contains("avalonia.app"))
            .unwrap_or(false);
        if !installed {
            task.report(0, Some(2), Some("Installing Avalonia.Templates"));
            let out = host::run_command(
                &Command::new("dotnet").args(["new", "install", "Avalonia.Templates"]),
                Some(&project),
                None,
            )?;
            if out.status != Some(0) {
                return Err(Error::Failed(format!(
                    "Could not install Avalonia.Templates:\n{}",
                    tail(&format!("{}{}", out.stdout, out.stderr), 3000)
                )));
            }
        }
        task.report(1, Some(2), Some("Running dotnet new"));
        let mut command = Command::new("dotnet").args([
            "new",
            &template,
            "-o",
            &name,
            "-n",
            &name,
            "--no-restore",
        ]);
        // Avalonia 12 templates default to net11.0 even when the selected SDK is
        // .NET 10; ask for net10.0 explicitly so new projects build on the
        // minimum supported SDK (and on Windows 10 machines with .NET 10 only).
        if dotnet_sdk_major(&project).is_some_and(|major| major <= 10) {
            command = command.arg("-f").arg("net10.0");
        }
        let out = host::run_command(&command, Some(&project), None)?;
        if out.status != Some(0) {
            return Err(Error::Failed(format!(
                "dotnet new {template} failed:\n{}",
                tail(&format!("{}{}", out.stdout, out.stderr), 3000)
            )));
        }
        let new_dir = join(&root, &name);
        host::notify(
            NotificationLevel::Info,
            "Avalonia project created",
            &format!(
                "{new_dir}\nOpen the new window and edit any .axaml file: the Avalonia Preview opens beside it."
            ),
        );
        let _ = host::open_project(&new_dir, true);
        Ok(None)
    }
}

/// The body of `Plugin::run_command`: dispatches the commands registered by
/// `register_plugin!` to the implementations in this module.
pub(super) fn run_command(
    main: &mut Main,
    id: &str,
    ctx: &Invocation,
    arg: Option<&str>,
) -> Result<Option<String>, Error> {
    match id {
        "preview" | "restart-preview" => {
            if !preview_enabled() {
                main.enter_preview_disabled();
                host::notify(NotificationLevel::Info, "Avalonia", preview_disabled_notice());
                let _ = host::open_settings(None);
            } else if let (Some(project), Some(path)) = (ctx.project(), focused_axaml(ctx)) {
                if id == "restart-preview" {
                    main.reset_preview(&project_key(&project), &path);
                } else {
                    host::notify(NotificationLevel::Info, "Avalonia", "Choose Editor and Preview or Preview Only in the AXAML editor header.");
                }
            } else {
                host::notify(NotificationLevel::Info, "Avalonia", "Open an .axaml file to preview it.");
            }
            Ok(None)
        }
        "preview-settings" => {
            host::open_settings(None)?;
            Ok(None)
        }
        "new-project" => main.new_project(ctx),
        "new-user-control" => main.create_paired_files(ctx, arg, "UserControl"),
        "new-window" => main.create_paired_files(ctx, arg, "Window"),
        other => Err(Error::NotFound(format!("command {other}"))),
    }
}
