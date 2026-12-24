// Minimal design-only host application used as a fallback when the project's own
// App.Initialize crashes in the designer (for example Prism/DryIoc CreateShell
// constructing a window whose runtime services are unavailable in design mode).
//
// The Avalonia designer HostApp starts the assembly passed as --app, calls the
// entry type's static BuildAvaloniaApp() and then SetupWithoutStarting(). This
// shim supplies an Application whose Initialize only loads the real App's
// App.axaml resources/styles — it never runs the real App.Initialize, so no
// shell, DI container or runtime services are needed — while the previewed XAML
// still gets the project's themes, styles and resources.
using System;
using System.Collections.Generic;
using System.Reflection;
using Avalonia;
using Avalonia.Controls;
using Avalonia.Markup.Xaml;

namespace AvaloniaPreviewDesignHost;

internal static class Program
{
    [STAThread]
    public static void Main() { }

    public static AppBuilder BuildAvaloniaApp() =>
        AppBuilder.Configure<PreviewDesignApplication>().UsePlatformDetect();
}

public sealed class PreviewDesignApplication : Application
{
    public override void Initialize()
    {
        var appPath = Environment.GetEnvironmentVariable("OPENIDEA_PREVIEW_REAL_APP");
        if (string.IsNullOrWhiteSpace(appPath)) return;

        Assembly assembly;
        try { assembly = Assembly.LoadFrom(appPath); }
        catch { return; }

        var appType = FindApplicationType(assembly);
        if (appType is null) return;

        Application? template;
        try { template = Activator.CreateInstance(appType) as Application; }
        catch { return; }
        if (template is null) return;

        try { AvaloniaXamlLoader.Load(template); }
        catch { /* the real App.axaml could not be loaded; render with defaults */ }

        try
        {
            var styles = new List<Avalonia.Styling.IStyle>();
            foreach (var style in template.Styles)
                styles.Add(style);
            foreach (var style in styles)
                Styles.Add(style);
        }
        catch { }

        try
        {
            foreach (var pair in template.Resources)
                Resources[pair.Key] = pair.Value;
        }
        catch { }

        try { RequestedThemeVariant = template.RequestedThemeVariant; }
        catch { }
    }

    private static Type? FindApplicationType(Assembly assembly)
    {
        Type?[] types;
        try { types = assembly.GetTypes(); }
        catch (ReflectionTypeLoadException error) { types = error.Types; }
        catch { return null; }
        foreach (var type in types)
        {
            if (type is null || type.IsAbstract || type == typeof(PreviewDesignApplication)) continue;
            if (typeof(Application).IsAssignableFrom(type)) return type;
        }
        return null;
    }
}
