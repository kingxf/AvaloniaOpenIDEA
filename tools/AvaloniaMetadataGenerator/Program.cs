// Generates plugin/src/avalonia_metadata.json from Avalonia assemblies.
// Usage: dotnet run --project tools/AvaloniaMetadataGenerator -- \
//          --assemblies <dir-with-avalonia-dlls> --out plugin/src/avalonia_metadata.json
using System.Reflection;
using System.Runtime.Loader;
using System.Text.Json;

var assembliesDir = "";
var output = "plugin/src/avalonia_metadata.json";
for (var i = 0; i < args.Length; i++)
{
    if (args[i] == "--assemblies" && i + 1 < args.Length) assembliesDir = args[++i];
    else if (args[i] == "--out" && i + 1 < args.Length) output = args[++i];
}
if (string.IsNullOrWhiteSpace(assembliesDir) || !Directory.Exists(assembliesDir))
{
    Console.Error.WriteLine("Usage: AvaloniaMetadataGenerator --assemblies <dir> [--out <json>]");
    return 1;
}

var bin = Path.GetFullPath(assembliesDir);
var types = new Dictionary<string, Type>();
AssemblyLoadContext.Default.Resolving += (ctx, name) =>
{
    var candidate = Path.Combine(bin, name.Name + ".dll");
    return File.Exists(candidate) ? ctx.LoadFromAssemblyPath(candidate) : null;
};

foreach (var file in Directory.GetFiles(bin, "Avalonia*.dll").OrderBy(p => p, StringComparer.Ordinal))
{
    var name = Path.GetFileName(file);
    if (name.Contains("12Demo") || name.Contains("Designer") || name.Contains("Remote") ||
        name.Contains("Diagnostics") || name.Contains("Win32") || name.Contains("X11") ||
        name.Contains("macOS") || name.Contains("Native") || name.Contains("FreeDesktop") ||
        name.Contains("Skia") || name.Contains("HarfBuzz") || name.Contains("OpenGL") ||
        name.Contains("Vulkan") || name.Contains("Metal"))
    {
        continue;
    }
    try
    {
        var assembly = AssemblyLoadContext.Default.LoadFromAssemblyPath(file);
        Type[] loaded;
        try { loaded = assembly.GetTypes(); }
        catch (ReflectionTypeLoadException e) { loaded = e.Types.Where(t => t != null).ToArray(); }
        foreach (var type in loaded)
        {
            if (type == null || (!type.IsPublic && !type.IsNestedPublic)) continue;
            if (type.Namespace == null || !type.Namespace.StartsWith("Avalonia")) continue;
            if (type.FullName == null || type.FullName.Contains('<') || type.FullName.Contains('`')) continue;
            types[type.FullName] = type;
        }
        Console.Error.WriteLine($"{name}: {loaded.Length} types");
    }
    catch (Exception e)
    {
        Console.Error.WriteLine($"skip {name}: {e.GetType().Name}: {e.Message}");
    }
}

var list = new List<object>();
foreach (var type in types.Values.OrderBy(t => t.FullName, StringComparer.Ordinal))
{
    var members = new List<object>();
    foreach (var p in type.GetProperties(BindingFlags.Public | BindingFlags.Instance | BindingFlags.Static | BindingFlags.DeclaredOnly))
    {
        if (p.GetIndexParameters().Length > 0) continue;
        members.Add(new { k = "P", n = p.Name, s = Pretty(p.PropertyType) });
    }
    foreach (var f in type.GetFields(BindingFlags.Public | BindingFlags.Instance | BindingFlags.Static | BindingFlags.DeclaredOnly))
    {
        if (f.Name.StartsWith("<")) continue;
        members.Add(new { k = "F", n = f.Name, s = Pretty(f.FieldType) });
    }
    foreach (var e in type.GetEvents(BindingFlags.Public | BindingFlags.Instance | BindingFlags.Static | BindingFlags.DeclaredOnly))
    {
        members.Add(new { k = "E", n = e.Name, s = Pretty(e.EventHandlerType) });
    }
    foreach (var m in type.GetMethods(BindingFlags.Public | BindingFlags.Instance | BindingFlags.Static | BindingFlags.DeclaredOnly))
    {
        if (m.IsSpecialName) continue;
        var parameters = string.Join(", ", m.GetParameters().Select(pr => Pretty(pr.ParameterType) + " " + pr.Name));
        members.Add(new { k = "M", n = m.Name, s = $"{Pretty(m.ReturnType)}({parameters})" });
    }
    var baseName = "";
    try
    {
        if (type.BaseType != null) baseName = type.BaseType.FullName ?? type.BaseType.Name;
        if (baseName.StartsWith("System.") || baseName == "Object") baseName = "";
    }
    catch { }
    list.Add(new
    {
        n = type.FullName,
        s = type.Name,
        b = baseName,
        k = type.IsInterface ? "interface" : type.IsEnum ? "enum" : type.IsValueType ? "struct" : "class",
        m = members,
    });
}

Directory.CreateDirectory(Path.GetDirectoryName(Path.GetFullPath(output))!);
File.WriteAllText(output, JsonSerializer.Serialize(list, new JsonSerializerOptions
{
    Encoder = System.Text.Encodings.Web.JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
}));
Console.Error.WriteLine($"Wrote {list.Count} types to {output}");
return 0;

static string Pretty(Type type)
{
    if (type == null) return "";
    if (type.IsArray) return Pretty(type.GetElementType()) + "[]";
    if (type.IsGenericType)
    {
        var name = type.Name.Split('`')[0];
        return name + "<" + string.Join(", ", type.GetGenericArguments().Select(Pretty)) + ">";
    }
    return type.Name;
}
