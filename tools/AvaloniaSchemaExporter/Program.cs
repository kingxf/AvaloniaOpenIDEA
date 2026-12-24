// Exports the control/property/event schema embedded in the plugin
// (plugin/src/axaml-schema.json) from an Avalonia output directory. Scans every
// public StyledElement-derived control in Avalonia.Controls (and any other
// assembly in the directory that provides such types) so completion and inline
// diagnostics cover all standard Avalonia controls without consulting axsg-lsp.
//
// Usage: AvaloniaSchemaExporter <assemblies-dir> <output-json>
using System.Collections;
using System.Reflection;
using System.Runtime.Loader;
using System.Text;
using System.Text.Json;

if (args.Length < 2)
{
    Console.Error.WriteLine("usage: AvaloniaSchemaExporter <assemblies-dir> <output-json>");
    return 2;
}
var assembliesDir = Path.GetFullPath(args[0]);
var outputPath = Path.GetFullPath(args[1]);
if (!Directory.Exists(assembliesDir))
{
    Console.Error.WriteLine($"assemblies directory not found: {assembliesDir}");
    return 2;
}

// Resolve Avalonia dependencies from the project's own output directory.
AssemblyLoadContext.Default.Resolving += (context, name) =>
{
    var candidate = Path.Combine(assembliesDir, name.Name + ".dll");
    if (!name.Name!.StartsWith("System", StringComparison.Ordinal) && File.Exists(candidate))
        return context.LoadFromAssemblyPath(candidate);
    return null;
};

var assemblies = new List<Assembly>();
foreach (var file in Directory.EnumerateFiles(assembliesDir, "*.dll")
             .Where(path => !path.EndsWith(".resources.dll", StringComparison.OrdinalIgnoreCase))
             .OrderBy(path => path, StringComparer.OrdinalIgnoreCase))
{
    var name = Path.GetFileNameWithoutExtension(file);
    if (name.StartsWith("Avalonia.", StringComparison.OrdinalIgnoreCase) || name.Equals("Avalonia", StringComparison.OrdinalIgnoreCase))
    {
        try { assemblies.Add(AssemblyLoadContext.Default.LoadFromAssemblyPath(file)); }
        catch { /* native or bad image */ }
    }
}

var controls = new Dictionary<string, Dictionary<string, string>>(StringComparer.Ordinal);
foreach (var assembly in assemblies)
{
    Type?[] types;
    try { types = assembly.GetExportedTypes(); }
    catch (ReflectionTypeLoadException error) { types = error.Types; }
    catch { continue; }
    foreach (var type in types)
    {
        if (type is null || !type.IsClass || type.IsAbstract || type.IsGenericTypeDefinition) continue;
        if (!DerivesFrom(type, "Avalonia.StyledElement")) continue;
        if (controls.ContainsKey(type.Name)) continue;
        var members = new Dictionary<string, string>(StringComparer.Ordinal);
        try
        {
            foreach (var property in type.GetProperties(BindingFlags.Public | BindingFlags.Instance | BindingFlags.FlattenHierarchy))
            {
                if (property.GetIndexParameters().Length > 0) continue;
                var propertyType = Nullable.GetUnderlyingType(property.PropertyType) ?? property.PropertyType;
                members[property.Name] = propertyType.IsEnum && !propertyType.IsDefined(typeof(FlagsAttribute), false)
                    ? string.Join("|", Enum.GetNames(propertyType))
                    : propertyType == typeof(bool) ? "True|False"
                    : propertyType == typeof(double) || propertyType == typeof(float) || propertyType == typeof(decimal) ? "#number"
                    : propertyType == typeof(int) ? "#integer"
                    : "";
            }
            foreach (var evt in type.GetEvents(BindingFlags.Public | BindingFlags.Instance | BindingFlags.FlattenHierarchy))
            {
                var invoke = evt.EventHandlerType?.GetMethod("Invoke");
                if (invoke is null) continue;
                var parameters = invoke.GetParameters();
                var argument = invoke.ReturnType == typeof(void) && parameters.Length == 2
                    && parameters[0].ParameterType == typeof(object)
                    && IsSimpleTypeName(parameters[1].ParameterType.FullName)
                    ? parameters[1].ParameterType.FullName!
                    : "";
                members[evt.Name] = "#event:" + argument;
            }
        }
        catch { continue; }
        if (members.Count > 0) controls[type.Name] = members;
    }
}

var builder = new StringBuilder();
builder.Append("{\n");
var firstControl = true;
foreach (var (controlName, members) in controls.OrderBy(pair => pair.Key, StringComparer.Ordinal))
{
    if (!firstControl) builder.Append(",\n");
    firstControl = false;
    builder.Append('"').Append(JsonEncodedText.Encode(controlName)).Append("\":");
    builder.Append(JsonSerializer.Serialize(members, new JsonSerializerOptions { Encoder = System.Text.Encodings.Web.JavaScriptEncoder.UnsafeRelaxedJsonEscaping }));
}
builder.Append("\n}\n");
Directory.CreateDirectory(Path.GetDirectoryName(outputPath)!);
File.WriteAllText(outputPath, builder.ToString(), new UTF8Encoding(false));
Console.WriteLine($"wrote {controls.Count} controls, {controls.Values.Sum(map => map.Count)} members to {outputPath}");
return 0;

static bool DerivesFrom(Type type, string fullName)
{
    for (var current = type.BaseType; current is not null; current = current.BaseType)
        if (current.FullName == fullName) return true;
    return false;
}

static bool IsSimpleTypeName(string? name) =>
    !string.IsNullOrEmpty(name) && name.All(ch => char.IsLetterOrDigit(ch) || ch is '.' or '_' or '+');
