// AvaloniaDecompiler — resolves a type (and optionally a member) in the
// project's built assemblies and decompiles the declaring type to C# with
// ILSpy's ICSharpCode.Decompiler.
// Usage: AvaloniaDecompiler --assemblies <dir> --out-dir <dir> --type <name> [--member <name>]
// Prints one JSON line: {"ok":true,"fullType":"...","assembly":"...","file":"..."}
using System.Reflection.Metadata;
using System.Reflection.PortableExecutable;
using System.Text.Json;
using System.Security.Cryptography;
using System.Text;
using ICSharpCode.Decompiler;
using ICSharpCode.Decompiler.CSharp;
using ICSharpCode.Decompiler.Metadata;
using ICSharpCode.Decompiler.TypeSystem;

var assembliesDir = "";
var outDir = "";
var typeArg = "";
var memberArg = "";
var assemblyArg = "";
var xmlnsArg = "";
var assetsPath = "";
var frameworkArg = "";
var origin = "";
var targetArg = "";
var jsonOptions = new JsonSerializerOptions(JsonSerializerDefaults.Web);
for (var i = 0; i < args.Length; i++)
{
    if (args[i] == "--assemblies" && i + 1 < args.Length) assembliesDir = args[++i];
    else if (args[i] == "--out-dir" && i + 1 < args.Length) outDir = args[++i];
    else if (args[i] == "--type" && i + 1 < args.Length) typeArg = args[++i];
    else if (args[i] == "--member" && i + 1 < args.Length) memberArg = args[++i];
    else if (args[i] == "--assembly" && i + 1 < args.Length) assemblyArg = args[++i];
    else if (args[i] == "--xmlns" && i + 1 < args.Length) xmlnsArg = args[++i];
    else if (args[i] == "--assets" && i + 1 < args.Length) assetsPath = args[++i];
    else if (args[i] == "--framework" && i + 1 < args.Length) frameworkArg = args[++i];
    else if (args[i] == "--origin" && i + 1 < args.Length) origin = args[++i];
    else if (args[i] == "--target" && i + 1 < args.Length) targetArg = args[++i];
}
if (assembliesDir.Length == 0 || outDir.Length == 0 || (typeArg.Length == 0 && targetArg.Length == 0))
{
    EmitError("usage: AvaloniaDecompiler --assemblies <dir> --out-dir <dir> (--type <name> [--member <name>] | --target <symbol JSON>) [--origin <csproj>] [--assets <file>] [--framework <tfm>]");
    return 2;
}
if (targetArg.Length == 0 && !Directory.Exists(assembliesDir) && !File.Exists(assetsPath))
{
    EmitError("No build output or NuGet restore metadata was found. Restore the project and try again.");
    return 2;
}

try
{
    var assemblyFiles = EnumerateAssemblyFiles(assembliesDir, assetsPath, frameworkArg);
    var target = targetArg.Length == 0 ? null : JsonSerializer.Deserialize<SymbolTarget>(targetArg, jsonOptions);
    var resolved = target is null ? ResolveType(assemblyFiles, typeArg, assemblyArg, xmlnsArg) : (target.Type, target.Module);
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

    var resolver = CreateResolver(assemblyPath, assemblyFiles);
    var decompiler = new CSharpDecompiler(assemblyPath, resolver, settings);
    var type = decompiler.TypeSystem.MainModule.GetTypeDefinition(new FullTypeName(fullName));
    if (type is null || SymbolTarget.From(type) is not { } root)
    {
        EmitError($"Cannot load type {fullName} from {Path.GetFileName(assemblyPath)}.");
        return 3;
    }
    if (target is not null && target.Mvid != root.Mvid)
    {
        EmitError("The referenced assembly has changed. Reopen the decompiled source from AXAML and try again.");
        return 4;
    }

    if (target is null && memberArg.Length > 0)
    {
        IType? owner = type;
        IMember? found = null;
        var owners = new HashSet<IType>();
        var names = new[] { memberArg, memberArg + "Property", "Get" + memberArg, "Set" + memberArg };
        while (owner is not null && owner.Kind != TypeKind.Unknown && owners.Add(owner))
        {
            var members = owner.GetMembers(m => names.Contains(m.Name), GetMemberOptions.IgnoreInheritedMembers);
            found = members.Where(m => m.Name == memberArg || m.IsStatic)
                .OrderBy(m => Array.IndexOf(names, m.Name)).FirstOrDefault();
            if (found is not null) break;
            owner = owner.DirectBaseTypes.FirstOrDefault(b => b.Kind == TypeKind.Class);
        }
        if (found is null || SymbolTarget.From(found) is not { } memberTarget)
        {
            EmitError($"member {memberArg} was not found on {fullName} or its base types");
            return 4;
        }
        target = memberTarget;
        if (target.Module != root.Module || target.Type != root.Type)
        {
            fullName = target.Type;
            assemblyPath = target.Module;
            decompiler = new CSharpDecompiler(assemblyPath, CreateResolver(assemblyPath, assemblyFiles), settings);
        }
    }

    target ??= root;
    var identity = Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes($"{origin}\n{target.Module}\n{target.Mvid}\n{fullName}")))[..24];
    var safe = string.Concat(fullName.Take(80).Select(c => char.IsLetterOrDigit(c) || c is '.' or '_' or '-' ? c : '_'));
    Directory.CreateDirectory(outDir);
    var outPath = Path.Combine(outDir, $"AvaloniaDecompiled-docs-nav-{safe}-{identity}.cs");
    var syntax = decompiler.DecompileType(new FullTypeName(fullName));
    var (source, navigation) = NavigationWriter.Generate(syntax, settings);
    var position = navigation.Declaration(target);
    if (position is null)
    {
        EmitError($"The requested declaration was not emitted for {fullName}.");
        return 4;
    }
    WriteAtomic(outPath, source);
    WriteAtomic(outPath + ".links.json", JsonSerializer.Serialize(new
    {
        origin,
        fingerprint = NavigationWriter.Fingerprint(source),
        links = navigation.Links(),
    }, jsonOptions));
    Console.WriteLine(JsonSerializer.Serialize(new
    {
        ok = true,
        fullType = fullName,
        assembly = Path.GetFileName(assemblyPath),
        file = outPath,
        position,
    }, jsonOptions));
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

static void WriteAtomic(string path, string text)
{
    var temporary = path + "." + Environment.ProcessId + ".tmp";
    File.WriteAllText(temporary, text);
    File.Move(temporary, path, true);
}

static (string FullName, string File)? ResolveType(
    IEnumerable<string> assemblyFiles, string name, string assembly, string xmlns)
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
            if (!md.IsAssembly) continue;
            var definition = md.GetAssemblyDefinition();
            if (assembly.Length > 0 && !string.Equals(md.GetString(definition.Name), assembly, StringComparison.OrdinalIgnoreCase))
                continue;
            var namespaces = xmlns.Length == 0 ? null : GetXmlNamespaces(md, definition, xmlns);
            if (namespaces is { Count: 0 }) continue;
            foreach (var handle in md.TypeDefinitions)
            {
                var td = md.GetTypeDefinition(handle);
                if (td.IsNested) continue;
                var tdName = md.GetString(td.Name);
                if (tdName != (exact ? name[(name.LastIndexOf('.') + 1)..] : name)) continue;
                var ns = md.GetString(td.Namespace);
                if (namespaces is not null && !namespaces.Contains(ns)) continue;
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

static HashSet<string> GetXmlNamespaces(MetadataReader metadata, AssemblyDefinition assembly, string xmlns)
{
    var namespaces = new HashSet<string>(StringComparer.Ordinal);
    foreach (var handle in assembly.GetCustomAttributes())
    {
        var attribute = metadata.GetCustomAttribute(handle);
        if (attribute.Constructor.Kind != HandleKind.MemberReference) continue;
        var constructor = metadata.GetMemberReference((MemberReferenceHandle)attribute.Constructor);
        if (constructor.Parent.Kind != HandleKind.TypeReference) continue;
        var type = metadata.GetTypeReference((TypeReferenceHandle)constructor.Parent);
        if (!metadata.StringComparer.Equals(type.Namespace, "Avalonia.Metadata")
            || !metadata.StringComparer.Equals(type.Name, "XmlnsDefinitionAttribute")) continue;
        var value = metadata.GetBlobReader(attribute.Value);
        if (value.ReadUInt16() == 1 && value.ReadSerializedString() == xmlns
            && value.ReadSerializedString() is { } clrNamespace)
            namespaces.Add(clrNamespace);
    }
    return namespaces;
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
