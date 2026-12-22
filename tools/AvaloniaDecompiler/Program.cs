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
for (var i = 0; i < args.Length; i++)
{
    if (args[i] == "--assemblies" && i + 1 < args.Length) assembliesDir = args[++i];
    else if (args[i] == "--out-dir" && i + 1 < args.Length) outDir = args[++i];
    else if (args[i] == "--type" && i + 1 < args.Length) typeArg = args[++i];
    else if (args[i] == "--member" && i + 1 < args.Length) memberArg = args[++i];
}
if (assembliesDir.Length == 0 || outDir.Length == 0 || typeArg.Length == 0)
{
    EmitError("usage: AvaloniaDecompiler --assemblies <dir> --out-dir <dir> --type <name> [--member <name>]");
    return 2;
}
if (!Directory.Exists(assembliesDir))
{
    EmitError($"assemblies directory not found: {assembliesDir}");
    return 2;
}

try
{
    var resolved = ResolveType(assembliesDir, typeArg);
    if (resolved is null)
    {
        EmitError($"type {typeArg} was not found in {assembliesDir}");
        return 3;
    }
    var (fullName, assemblyPath) = resolved.Value;
    var settings = new DecompilerSettings
    {
        ThrowOnAssemblyResolveErrors = false,
        ShowXmlDocumentation = false,
    };

    if (memberArg.Length > 0)
    {
        var resolver = new UniversalAssemblyResolver(assemblyPath, false, null);
        resolver.AddSearchDirectory(assembliesDir);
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
            var declaringResolved = ResolveType(assembliesDir, declaringName);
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
    var outPath = Path.Combine(outDir, $"AvaloniaDecompiled-{safe}.cs");
    if (!File.Exists(outPath) || new FileInfo(outPath).Length == 0)
    {
        var resolver = new UniversalAssemblyResolver(assemblyPath, false, null);
        resolver.AddSearchDirectory(assembliesDir);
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

static (string FullName, string File)? ResolveType(string dir, string name)
{
    var exact = name.Contains('.');
    var candidates = new List<(int rank, string fullName, string file)>();
    var files = Directory.EnumerateFiles(dir, "*.dll")
        .Where(f => !f.EndsWith(".resources.dll", StringComparison.OrdinalIgnoreCase))
        .OrderBy(f => Rank(f, name))
        .ThenBy(f => f, StringComparer.OrdinalIgnoreCase);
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
                var rank = fullName.StartsWith("Avalonia", StringComparison.Ordinal) ? 0
                    : fullName.StartsWith("System", StringComparison.Ordinal) ? 2 : 1;
                candidates.Add((rank, fullName, file));
                // Files are visited in preference order (Avalonia*.dll first), so the
                // first match is the best one and scanning hundreds of other DLLs can stop.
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
