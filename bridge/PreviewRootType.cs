using System.Reflection;
using System.Reflection.Metadata;
using System.Reflection.PortableExecutable;
using System.Xml.Linq;

namespace AvaloniaPreviewBridge;

internal static class PreviewRootType
{
    internal static XName? FindConstructibleBase(XName root, string localAssembly)
    {
        var xmlNamespace = root.NamespaceName;
        var prefix = xmlNamespace.StartsWith("using:", StringComparison.Ordinal) ? "using:" : "clr-namespace:";
        if (!xmlNamespace.StartsWith(prefix, StringComparison.Ordinal)) return null;
        var parts = xmlNamespace[prefix.Length..].Split(";assembly=", 2, StringSplitOptions.None);
        var folder = Path.GetDirectoryName(localAssembly)!;
        var assembly = parts.Length == 2 ? AssemblyFile(folder, parts[1]) : localAssembly;
        var typeNamespace = parts[0];
        var typeName = root.LocalName;
        try
        {
            for (var depth = 0; depth < 32 && assembly is not null; depth++)
            {
                using var stream = File.OpenRead(assembly);
                using var pe = new PEReader(stream);
                var reader = pe.GetMetadataReader();
                var typeHandle = reader.TypeDefinitions.FirstOrDefault(handle =>
                {
                    var definition = reader.GetTypeDefinition(handle);
                    return reader.StringComparer.Equals(definition.Name, typeName) &&
                        reader.StringComparer.Equals(definition.Namespace, typeNamespace) &&
                        definition.GetDeclaringType().IsNil;
                });
                if (typeHandle.IsNil || typeNamespace == "System") return null;
                var type = reader.GetTypeDefinition(typeHandle);
                if (CanConstruct(reader, type))
                    return depth == 0 ? null : XName.Get(typeName, $"clr-namespace:{typeNamespace};assembly={Path.GetFileNameWithoutExtension(assembly)}");
                switch (type.BaseType.Kind)
                {
                    case HandleKind.TypeDefinition:
                        var definition = reader.GetTypeDefinition((TypeDefinitionHandle)type.BaseType);
                        typeName = reader.GetString(definition.Name);
                        typeNamespace = reader.GetString(definition.Namespace);
                        break;
                    case HandleKind.TypeReference:
                        var reference = reader.GetTypeReference((TypeReferenceHandle)type.BaseType);
                        typeName = reader.GetString(reference.Name);
                        typeNamespace = reader.GetString(reference.Namespace);
                        if (reference.ResolutionScope.Kind == HandleKind.AssemblyReference)
                        {
                            var target = reader.GetAssemblyReference((AssemblyReferenceHandle)reference.ResolutionScope);
                            assembly = AssemblyFile(folder, reader.GetString(target.Name));
                        }
                        else if (reference.ResolutionScope.Kind != HandleKind.ModuleDefinition) return null;
                        break;
                    default:
                        return null;
                }
            }
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or BadImageFormatException)
        {
            return null;
        }
        return null;
    }

    private static string? AssemblyFile(string folder, string assemblyName) =>
        assemblyName.Length > 0 && assemblyName.IndexOfAny(['/', '\\', ':', '\0']) < 0
            ? Path.Combine(folder, assemblyName + ".dll")
            : null;

    private static bool CanConstruct(MetadataReader reader, TypeDefinition type)
    {
        if ((type.Attributes & (TypeAttributes.VisibilityMask | TypeAttributes.Abstract)) != TypeAttributes.Public)
            return false;
        foreach (var handle in type.GetMethods())
        {
            var method = reader.GetMethodDefinition(handle);
            if ((method.Attributes & MethodAttributes.MemberAccessMask) != MethodAttributes.Public ||
                !reader.StringComparer.Equals(method.Name, ".ctor")) continue;
            var signature = reader.GetBlobReader(method.Signature);
            if (!signature.ReadSignatureHeader().IsGeneric && signature.ReadCompressedInteger() == 0) return true;
        }
        return false;
    }
}
