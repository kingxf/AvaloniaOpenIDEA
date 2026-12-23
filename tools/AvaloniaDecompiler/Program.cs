// AvaloniaDecompiler — resolves a type (and optionally a member) in the
// project's built assemblies and decompiles the declaring type to C# with
// ILSpy's ICSharpCode.Decompiler.
// Usage: AvaloniaDecompiler --assemblies <dir> --out-dir <dir> --type <name> [--member <name>]
// Prints one JSON line: {"ok":true,"fullType":"...","assembly":"...","file":"..."}
using System.Reflection.Metadata;
using System.Reflection.PortableExecutable;
using System.Text.Json;
using ICSharpCode.Decompiler;
using ICSharpCode.Decompiler.CSharp;
using ICSharpCode.Decompiler.Metadata;
using ICSharpCode.Decompiler.TypeSystem;

var assembliesDir = "";
var outDir = "";
var typeArg = "";
var memberArg = "";
var assetsPath = "";
var frameworkArg = "";
for (var i = 0; i < args.Length; i++)
{
    if (args[i] == "--assemblies" && i + 1 < args.Length) assembliesDir = args[++i];
    else if (args[i] == "--out-dir" && i + 1 < args.Length) outDir = args[++i];
    else if (args[i] == "--type" && i + 1 < args.Length) typeArg = args[++i];
    else if (args[i] == "--member" && i + 1 < args.Length) memberArg = args[++i];
    else if (args[i] == "--assets" && i + 1 < args.Length) assetsPath = args[++i];
    else if (args[i] == "--framework" && i + 1 < args.Length) frameworkArg = args[++i];
}
if (assembliesDir.Length == 0 || outDir.Length == 0 || typeArg.Length == 0)
{
    EmitError("usage: AvaloniaDecompiler --assemblies <dir> --out-dir <dir> --type <name> [--member <name>] [--assets <file>] [--framework <tfm>]");
    return 2;
}
if (!Directory.Exists(assembliesDir) && !File.Exists(assetsPath))
{
    EmitError("No build output or NuGet restore metadata was found. Restore the project and try again.");
    return 2;
}

try
{
    var assemblyFiles = EnumerateAssemblyFiles(assembliesDir, assetsPath, frameworkArg);
    var resolved = ResolveType(assemblyFiles, typeArg);
    if (resolved is null)
    {
        EmitError($"Type {typeArg} was not found in the build output or restored dependencies. Restore the project, then try again.");
        return 3;
    }
    var (fullName, assemblyPath) = resolved.Value;
    var settings = new DecompilerSettings
    {
        ThrowOnAssemblyResolveErrors = false,
        ShowXmlDocumentation = true,
    };

    if (memberArg.Length > 0)
    {
        var resolver = CreateResolver(assemblyPath, assemblyFiles);
        var probe = new CSharpDecompiler(assemblyPath, resolver, settings);
        var typeSystem = probe.TypeSystem;
        IType? type = typeSystem.FindType(new FullTypeName(fullName));
        IMember? found = null;
        for (var depth = 0; depth < 16 && type is not null && type.Kind != TypeKind.Unknown; depth++)
        {
            var names = new[] { memberArg, memberArg + "Property" };
            var members = type.GetMembers(m => names.Contains(m.Name), GetMemberOptions.IgnoreInheritedMembers);
            found = members.OrderBy(m => m.Name == memberArg ? 0 : 1).FirstOrDefault();
            if (found is not null) break;
            type = type.DirectBaseTypes.FirstOrDefault(b => b.Kind == TypeKind.Class);
        }
        if (found is null)
        {
            EmitError($"member {memberArg} was not found on {fullName} or its base types");
            return 4;
        }
        var declaring = found.DeclaringTypeDefinition;
        if (declaring is not null)
        {
            var declaringName = declaring.ReflectionName;
            if (declaringName.Contains('+') || declaringName.Contains('/'))
            {
                EmitError($"member {memberArg} is declared on nested type {declaringName}");
                return 4;
            }
            var declaringResolved = ResolveType(assemblyFiles, declaringName);
            if (declaringResolved is null)
            {
                EmitError($"declaring type {declaringName} was not found in {assembliesDir}");
                return 4;
            }
            fullName = declaringName;
            assemblyPath = declaringResolved.Value.Item2;
        }
    }

    var safe = string.Concat(fullName.Select(c => char.IsLetterOrDigit(c) || c is '.' or '_' or '-' ? c : '_'));
    Directory.CreateDirectory(outDir);
    var outPath = Path.Combine(outDir, $"AvaloniaDecompiled-docs-{safe}.cs");
    if (!File.Exists(outPath) || new FileInfo(outPath).Length == 0)
    {
        var resolver = CreateResolver(assemblyPath, assemblyFiles);
        var decompiler = new CSharpDecompiler(assemblyPath, resolver, settings);
        var text = decompiler.DecompileTypeAsString(new FullTypeName(fullName));
        var tmp = outPath + ".tmp";
        File.WriteAllText(tmp, text);
        File.Move(tmp, outPath, true);
    }
    Console.WriteLine(JsonSerializer.Serialize(new
    {
        ok = true,
        fullType = fullName,
        assembly = Path.GetFileName(assemblyPath),
        file = outPath,
    }));
    return 0;
}
catch (Exception e)
{
    EmitError(e.Message);
    return 1;
}

static void EmitError(string message)
{
    Console.WriteLine(JsonSerializer.Serialize(new { ok = false, error = message }));
    Console.Error.WriteLine(message);
}

static (string FullName, string File)? ResolveType(IEnumerable<string> assemblyFiles, string name)
{
    var exact = name.Contains('.');
    var files = assemblyFiles
        .Where(f => !f.EndsWith(".resources.dll", StringComparison.OrdinalIgnoreCase))
        .OrderBy(f => Rank(f, name));
    foreach (var file in files)
    {
        try
        {
            using var fs = File.OpenRead(file);
            using var pe = new PEReader(fs);
            if (!pe.HasMetadata) continue;
            var md = pe.GetMetadataReader();
            foreach (var handle in md.TypeDefinitions)
            {
                var td = md.GetTypeDefinition(handle);
                if (td.IsNested) continue;
                var tdName = md.GetString(td.Name);
                if (tdName != (exact ? name[(name.LastIndexOf('.') + 1)..] : name)) continue;
                var ns = md.GetString(td.Namespace);
                var fullName = ns.Length == 0 ? tdName : ns + "." + tdName;
                if (exact && fullName != name) continue;
                return (fullName, file);
            }
        }
        catch
        {
            // Native or malformed file.
        }
    }
    return null;
}

static UniversalAssemblyResolver CreateResolver(string assemblyPath, IEnumerable<string> assemblyFiles)
{
    var resolver = new UniversalAssemblyResolver(assemblyPath, false, null);
    foreach (var directory in assemblyFiles
        .Select(Path.GetDirectoryName)
        .Where(directory => !string.IsNullOrEmpty(directory))
        .Distinct(StringComparer.OrdinalIgnoreCase))
        resolver.AddSearchDirectory(directory!);
    return resolver;
}

static IReadOnlyList<string> EnumerateAssemblyFiles(string directory, string assetsPath, string framework)
{
    var paths = new List<string>();
    if (Directory.Exists(directory))
        paths.AddRange(Directory.EnumerateFiles(directory, "*.dll").Order(StringComparer.OrdinalIgnoreCase));
    if (!File.Exists(assetsPath))
        return paths;

    try
    {
        using var assets = JsonDocument.Parse(File.ReadAllText(assetsPath));
        var root = assets.RootElement;
        if (!root.TryGetProperty("targets", out var targets)
            || !root.TryGetProperty("libraries", out var libraries)
            || !root.TryGetProperty("packageFolders", out var folders))
            return paths;

        var target = targets.EnumerateObject().FirstOrDefault(entry =>
            string.Equals(entry.Name, framework, StringComparison.OrdinalIgnoreCase)
            || entry.Name.StartsWith(framework + "/", StringComparison.OrdinalIgnoreCase));
        if (target.Value.ValueKind == JsonValueKind.Undefined)
            target = targets.EnumerateObject().FirstOrDefault();
        if (target.Value.ValueKind != JsonValueKind.Object)
            return paths;

        var files = new HashSet<string>(paths, StringComparer.OrdinalIgnoreCase);
        foreach (var dependency in target.Value.EnumerateObject())
        {
            if (!libraries.TryGetProperty(dependency.Name, out var library)
                || !library.TryGetProperty("type", out var type) || type.GetString() != "package"
                || !library.TryGetProperty("path", out var packagePath) || packagePath.GetString() is not { } package
                || !dependency.Value.TryGetProperty("runtime", out var runtime))
                continue;

            foreach (var asset in runtime.EnumerateObject())
            {
                if (!asset.Name.EndsWith(".dll", StringComparison.OrdinalIgnoreCase))
                    continue;
                foreach (var folder in folders.EnumerateObject())
                {
                    var path = Path.Combine(folder.Name, package, asset.Name);
                    if (!File.Exists(path))
                        continue;
                    if (files.Add(path))
                        paths.Add(path);
                    break;
                }
            }
        }
    }
    catch (JsonException) { }
    catch (IOException) { }

    return paths;
}

static int Rank(string file, string name)
{
    var fileName = Path.GetFileNameWithoutExtension(file);
    if (fileName.StartsWith("Avalonia", StringComparison.OrdinalIgnoreCase))
    {
        if (name.StartsWith(fileName, StringComparison.OrdinalIgnoreCase)) return 0;
        return 1;
    }
    var head = name.Split('.')[0];
    return fileName.Equals(head, StringComparison.OrdinalIgnoreCase) ? 2 : 3;
}
