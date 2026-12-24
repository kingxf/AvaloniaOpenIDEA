using System.Globalization;
using System.Reflection.Metadata.Ecma335;
using System.Text;
using ICSharpCode.Decompiler;
using ICSharpCode.Decompiler.CSharp;
using ICSharpCode.Decompiler.CSharp.OutputVisitor;
using ICSharpCode.Decompiler.CSharp.Syntax;
using ICSharpCode.Decompiler.TypeSystem;

internal sealed record SymbolTarget(string Module, Guid Mvid, string Type, int Token)
{
    internal static SymbolTarget? From(IEntity entity)
    {
        if (entity is IMember member) entity = member.MemberDefinition;
        var file = entity.ParentModule?.MetadataFile;
        var owner = entity as ITypeDefinition ?? entity.DeclaringTypeDefinition;
        if (entity.MetadataToken.IsNil || owner is null || file is null || !Path.IsPathFullyQualified(file.FileName)) return null;
        while (owner.DeclaringTypeDefinition is { } parent) owner = parent;
        return new(file.FileName, file.Metadata.GetGuid(file.Metadata.GetModuleDefinition().Mvid), owner.ReflectionName,
            MetadataTokens.GetToken(entity.MetadataToken));
    }
}

internal sealed record SymbolPosition(int Line, int Col, int Width);
internal sealed record SymbolLink(SymbolPosition From, SymbolPosition? Local, SymbolTarget? Target);

internal sealed class NavigationWriter(TextWriter text) : TextWriterTokenWriter(text)
{
    private readonly Dictionary<object, SymbolPosition> declarations = new();
    private readonly List<(SymbolPosition From, object Symbol)> references = new();
    private AstNode? currentNode;

    internal static (string Source, NavigationWriter Navigation) Generate(SyntaxTree syntax, DecompilerSettings settings)
    {
        using var text = new StringWriter(CultureInfo.InvariantCulture);
        var navigation = new NavigationWriter(text);
        syntax.AcceptVisitor(new CSharpOutputVisitor(TokenWriter.InsertRequiredSpaces(navigation), settings.CSharpFormattingOptions));
        return (text.ToString(), navigation);
    }

    public override void StartNode(AstNode node) => currentNode = node;

    public override void EndNode(AstNode node) => currentNode = node.Parent;

    public override void WriteIdentifier(Identifier identifier)
    {
        var start = Location;
        base.WriteIdentifier(identifier);
        var position = new SymbolPosition(start.Line - 1, start.Column - 1, Location.Column - start.Column);
        if (position.Width <= 0 || (identifier.Parent ?? currentNode) is not { } node) return;

        var isDeclaration = node is EntityDeclaration or VariableInitializer or ParameterDeclaration;
        var symbol = GetSymbol(node) ?? (node is VariableInitializer && node.Parent is FieldDeclaration or EventDeclaration
            ? GetSymbol(node.Parent) : null);
        if (symbol is null) return;
        if (isDeclaration)
            declarations.TryAdd(symbol, position);
        else
            references.Add((position, symbol));
    }

    private static object? GetSymbol(AstNode node)
    {
        if (node.GetResolveResult() is ILVariableResolveResult variable) return variable.Variable;

        var symbol = node switch
        {
            AstType type when type.Parent is ObjectCreateExpression creation && creation.Type == type =>
                creation.GetSymbol() ?? node.GetSymbol(),
            Expression expression when expression.Parent is InvocationExpression invocation && invocation.Target == expression =>
                invocation.GetSymbol() ?? node.GetSymbol(),
            _ => node.GetSymbol(),
        };
        var entity = symbol is IType resolved ? resolved.GetDefinition() : symbol as IEntity;
        return entity is null ? null : SymbolTarget.From(entity);
    }

    internal SymbolPosition? Declaration(SymbolTarget symbol) => declarations.GetValueOrDefault(symbol);

    internal IEnumerable<SymbolLink> Links() => references.Select(reference =>
        declarations.TryGetValue(reference.Symbol, out var local)
            ? new SymbolLink(reference.From, local, null)
            : new SymbolLink(reference.From, null, reference.Symbol as SymbolTarget))
        .Where(link => link.Local is not null || link.Target is not null);

    internal static string Fingerprint(string source)
    {
        var hash = 14695981039346656037UL;
        foreach (var value in Encoding.UTF8.GetBytes(source.Replace("\r\n", "\n", StringComparison.Ordinal)))
            hash = unchecked((hash ^ value) * 1099511628211UL);
        return hash.ToString("x16", CultureInfo.InvariantCulture);
    }
}
