// AvaloniaDecompiler — decompiles one type from the project's referenced
// assemblies to C# with ILSpy's ICSharpCode.Decompiler.
// Usage: AvaloniaDecompiler --assemblies <dir> --type <full name> --out <file.cs>
using System.Reflection.Metadata;
using System.Reflection.PortableExecutable;
using ICSharpCode.Decompiler;
using ICSharpCode.Decompiler.CSharp;
using ICSharpCode.Decompiler.Metadata;
using ICSharpCode.Decompiler.TypeSystem;

var assembliesDir = "";
var typeName = "";
var outFile = "";
for (var i = 0; i < args.Length; i++)
{
    if (args[i] == "--assemblies" && i + 1 < args.Length) assembliesDir = args[++i];
    else if (args[i] == "--type" && i + 1 < args.Length) typeName = args[++i];
    else if (args[i] == "--out" && i + 1 < args.Length) outFile = args[++i];
}
if (assembliesDir.Length == 0 || typeName.Length == 0 || outFile.Length == 0)
{
    Console.Error.WriteLine("Usage: AvaloniaDecompiler --assemblies <dir> --type <Full.Type.Name> --out <file.cs>");
    return 2;
}
if (!Directory.Exists(assembliesDir))
{
    Console.Error.WriteLine($"Assemblies directory not found: {assembliesDir}");
    return 2;
}
if (typeName.Contains('+') || typeName.Contains('/'))
{
    Console.Error.WriteLine($"Nested types are not supported: {typeName}");
    return 3;
}

var found = FindAssembly(assembliesDir, typeName);
if (found is null)
{
    Console.Error.WriteLine($"Type {typeName} was not found in {assembliesDir}");
    return 3;
}

try
{
    var settings = new DecompilerSettings
    {
        ThrowOnAssemblyResolveErrors = false,
        ShowXmlDocumentation = false,
    };
    var resolver = new UniversalAssemblyResolver(found, false, null);
    resolver.AddSearchDirectory(assembliesDir);
    var decompiler = new CSharpDecompiler(found, resolver, settings);
    var text = decompiler.DecompileTypeAsString(new FullTypeName(typeName));
    var dir = Path.GetDirectoryName(Path.GetFullPath(outFile));
    if (!string.IsNullOrEmpty(dir)) Directory.CreateDirectory(dir);
    var tmp = outFile + ".tmp";
    File.WriteAllText(tmp, text);
    File.Move(tmp, outFile, true);
    Console.WriteLine($"ok\t{Path.GetFileName(found)}\t{text.Length}");
    return 0;
}
catch (Exception e)
{
    Console.Error.WriteLine(e.Message);
    return 1;
}

static string? FindAssembly(string dir, string typeName)
{
    var dot = typeName.LastIndexOf('.');
    var ns = dot > 0 ? typeName[..dot] : "";
    var name = dot > 0 ? typeName[(dot + 1)..] : typeName;
    var files = Directory.EnumerateFiles(dir, "*.dll")
        .Where(f => !f.EndsWith(".resources.dll", StringComparison.OrdinalIgnoreCase))
        .OrderBy(f => Rank(f, ns, typeName))
        .ThenBy(f => f, StringComparer.OrdinalIgnoreCase)
        .ToList();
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
                if (md.GetString(td.Namespace) != ns) continue;
                if (md.GetString(td.Name) != name) continue;
                return file;
            }
        }
        catch
        {
            // Native or malformed file.
        }
    }
    return null;
}

static int Rank(string file, string ns, string typeName)
{
    var fileName = Path.GetFileNameWithoutExtension(file);
    // Avalonia splits its public types across Avalonia*.dll; prefer those first
    // and the assembly whose name matches the namespace head.
    if (fileName.StartsWith("Avalonia", StringComparison.OrdinalIgnoreCase))
    {
        if (ns.StartsWith(fileName, StringComparison.OrdinalIgnoreCase)) return 0;
        return 1;
    }
    var head = typeName.Split('.')[0];
    return fileName.Equals(head, StringComparison.OrdinalIgnoreCase) ? 2 : 3;
}
