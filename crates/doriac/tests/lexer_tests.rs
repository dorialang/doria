use doriac::lexer::{Lexer, StringQuoteKind, TokenKind};
use doriac::source::SourceFile;

fn token_kinds(source: &str) -> Vec<TokenKind> {
    let source = SourceFile::new("test.doria", source);
    Lexer::new(&source)
        .lex()
        .expect("lexing should succeed")
        .into_iter()
        .map(|token| token.kind)
        .collect()
}

#[test]
fn lexes_declarations_and_generics() {
    let kinds = token_kinds(
        r#"let writable $name = "Doria";
Dictionary<string, int> $items = ["apples" => 5];"#,
    );

    assert!(matches!(kinds[0], TokenKind::Let));
    assert!(matches!(kinds[1], TokenKind::Writable));
    assert!(matches!(kinds[2], TokenKind::Variable(ref name) if name == "name"));
    assert!(matches!(kinds[6], TokenKind::Identifier(ref name) if name == "Dictionary"));
    assert!(kinds.iter().any(|kind| matches!(kind, TokenKind::FatArrow)));
}

#[test]
fn lexes_stage22_nullable_and_type_test_operators() {
    let kinds = token_kinds("?Label $label = null; $label?->name ?? ($value is string);");

    assert!(matches!(kinds[0], TokenKind::Question));
    assert!(kinds
        .iter()
        .any(|kind| matches!(kind, TokenKind::QuestionArrow)));
    assert!(kinds
        .iter()
        .any(|kind| matches!(kind, TokenKind::QuestionQuestion)));
    assert!(kinds.iter().any(|kind| matches!(kind, TokenKind::Is)));
}

#[test]
fn lexes_namespace_and_inheritance_grammar() {
    let kinds = token_kinds(
        r#"namespace Vendor\App;
class Child extends Vendor\Base implements Vendor\Contracts\Printable {}"#,
    );

    assert!(matches!(kinds[0], TokenKind::Namespace));
    assert!(kinds.iter().any(|kind| matches!(kind, TokenKind::Extends)));
    assert!(kinds
        .iter()
        .any(|kind| matches!(kind, TokenKind::Implements)));
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| matches!(kind, TokenKind::Backslash))
            .count(),
        4
    );
}

#[test]
fn lexes_import_and_include_keywords_without_crossing_identifier_boundaries() {
    let kinds = token_kinds(
        r#"use include uses useful includePath use_value include2 $use $include
"use" 'include' // use
/* include */"#,
    );

    assert!(matches!(kinds[0], TokenKind::Use));
    assert!(matches!(kinds[1], TokenKind::Include));
    assert!(matches!(kinds[2], TokenKind::Uses));
    for (index, expected) in [
        (3, "useful"),
        (4, "includePath"),
        (5, "use_value"),
        (6, "include2"),
    ] {
        assert!(
            matches!(&kinds[index], TokenKind::Identifier(name) if name == expected),
            "expected identifier `{expected}`, got {:?}",
            kinds[index]
        );
    }
    assert!(matches!(&kinds[7], TokenKind::Variable(name) if name == "use"));
    assert!(matches!(&kinds[8], TokenKind::Variable(name) if name == "include"));
    assert!(matches!(
        &kinds[9],
        TokenKind::StringLiteral { value, .. } if value == "use"
    ));
    assert!(matches!(
        &kinds[10],
        TokenKind::StringLiteral { value, .. } if value == "include"
    ));
    assert!(matches!(kinds[11], TokenKind::Eof));
}

#[test]
fn lexes_string_quote_kinds() {
    let kinds = token_kinds(r#"'{}' "{}""#);
    assert!(matches!(
        &kinds[0],
        TokenKind::StringLiteral {
            value,
            quote: StringQuoteKind::Single,
            ..
        } if value == "{}"
    ));
    assert!(matches!(
        &kinds[1],
        TokenKind::StringLiteral {
            value,
            quote: StringQuoteKind::Double,
            ..
        } if value == "{}"
    ));
}

#[test]
fn preserves_brace_backslashes_only_in_single_quoted_strings() {
    let kinds = token_kinds(r#"'\{\}' "\{\}""#);
    assert!(matches!(
        &kinds[0],
        TokenKind::StringLiteral {
            value,
            quote: StringQuoteKind::Single,
            ..
        } if value == "\\{\\}"
    ));
    assert!(matches!(
        &kinds[1],
        TokenKind::StringLiteral {
            value,
            quote: StringQuoteKind::Double,
            ..
        } if value == "{}"
    ));
}

#[test]
fn preserves_utf8_string_literal_characters() {
    let kinds = token_kinds(r#""Doria — café — 漢字 — 🎮""#);
    assert!(matches!(
        &kinds[0],
        TokenKind::StringLiteral { value, .. }
            if value == "Doria — café — 漢字 — 🎮"
    ));
}

#[test]
fn preserves_unknown_escapes_before_utf8_characters() {
    let kinds = token_kinds(r#""\\é\\漢\\🎮""#);
    assert!(matches!(
        &kinds[0],
        TokenKind::StringLiteral { value, .. } if value == "\\é\\漢\\🎮"
    ));
}

#[test]
fn lexes_basic_control_flow_keywords() {
    let kinds = token_kinds("if else while");
    assert!(matches!(kinds[0], TokenKind::If));
    assert!(matches!(kinds[1], TokenKind::Else));
    assert!(matches!(kinds[2], TokenKind::While));
}

#[test]
fn lexes_loop_control_keywords() {
    let kinds = token_kinds("break continue");
    assert!(matches!(kinds[0], TokenKind::Break));
    assert!(matches!(kinds[1], TokenKind::Continue));
}

#[test]
fn lexes_stage_9_iteration_tokens() {
    let kinds = token_kinds(
        r#"
for (let writable $i = 0; $i < 10; $i++) {
}

++$i;
--$i;
$i++;
$i--;

foreach (0..10 as $i) {
}

foreach (0..<10 as $i) {
}
"#,
    );

    assert!(kinds.iter().any(|kind| matches!(kind, TokenKind::For)));
    assert!(kinds.iter().any(|kind| matches!(kind, TokenKind::Foreach)));
    assert!(kinds.iter().any(|kind| matches!(kind, TokenKind::As)));
    assert!(kinds.iter().any(|kind| matches!(kind, TokenKind::PlusPlus)));
    assert!(kinds
        .iter()
        .any(|kind| matches!(kind, TokenKind::MinusMinus)));
    assert!(kinds.iter().any(|kind| matches!(kind, TokenKind::DotDot)));
    assert!(kinds
        .iter()
        .any(|kind| matches!(kind, TokenKind::DotDotLess)));
}

#[test]
fn lexes_checked_error_direction_keywords() {
    let kinds = token_kinds("try catch throw throws finally");
    assert!(matches!(kinds[0], TokenKind::Try));
    assert!(matches!(kinds[1], TokenKind::Catch));
    assert!(matches!(kinds[2], TokenKind::Throw));
    assert!(matches!(kinds[3], TokenKind::Throws));
    assert!(matches!(kinds[4], TokenKind::Finally));
}

#[test]
fn lexes_once_as_an_exact_keyword_without_leaking_into_nearby_text() {
    let kinds = token_kinds(
        r#"once onceOnly once_more once1 $once "once"
// once
"#,
    );

    assert_eq!(
        kinds
            .iter()
            .filter(|kind| matches!(kind, TokenKind::Once))
            .count(),
        1
    );
    assert!(matches!(kinds[0], TokenKind::Once));
    assert!(matches!(&kinds[1], TokenKind::Identifier(name) if name == "onceOnly"));
    assert!(matches!(&kinds[2], TokenKind::Identifier(name) if name == "once_more"));
    assert!(matches!(&kinds[3], TokenKind::Identifier(name) if name == "once1"));
    assert!(matches!(&kinds[4], TokenKind::Variable(name) if name == "once"));
    assert!(matches!(
        &kinds[5],
        TokenKind::StringLiteral { value, .. } if value == "once"
    ));
}

#[test]
fn lexes_closure_vocabulary_without_splitting_nearby_identifiers() {
    let kinds =
        token_kinds("fn with function functionality withdraw fnord => take writable $value, ()");

    assert_eq!(
        kinds,
        vec![
            TokenKind::Fn,
            TokenKind::With,
            TokenKind::Function,
            TokenKind::Identifier("functionality".to_string()),
            TokenKind::Identifier("withdraw".to_string()),
            TokenKind::Identifier("fnord".to_string()),
            TokenKind::FatArrow,
            TokenKind::Take,
            TokenKind::Writable,
            TokenKind::Variable("value".to_string()),
            TokenKind::Comma,
            TokenKind::LeftParen,
            TokenKind::RightParen,
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexes_boolean_word_operators() {
    let kinds = token_kinds("not and or xor");
    assert!(matches!(kinds[0], TokenKind::Not));
    assert!(matches!(kinds[1], TokenKind::And));
    assert!(matches!(kinds[2], TokenKind::Or));
    assert!(matches!(kinds[3], TokenKind::Xor));
}

#[test]
fn lexes_bitwise_and_before_an_adjacent_variable() {
    let kinds = token_kinds("$mask&$flag");
    assert_eq!(
        kinds,
        vec![
            TokenKind::Variable("mask".to_string()),
            TokenKind::Ampersand,
            TokenKind::Variable("flag".to_string()),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexes_stage_13_primitive_type_spellings() {
    let kinds =
        token_kinds("int int8 int16 int32 int64 uint8 uint16 uint32 uint64 float float32 float64");

    assert_eq!(
        kinds,
        vec![
            TokenKind::IntType,
            TokenKind::Int8Type,
            TokenKind::Int16Type,
            TokenKind::Int32Type,
            TokenKind::Int64Type,
            TokenKind::UInt8Type,
            TokenKind::UInt16Type,
            TokenKind::UInt32Type,
            TokenKind::UInt64Type,
            TokenKind::FloatType,
            TokenKind::Float32Type,
            TokenKind::Float64Type,
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexes_stage_13_integer_operators_and_compound_assignments() {
    let kinds = token_kinds("<< >> & | ^ ~ *= /= %= <<= >>= &= |= ^=");

    assert_eq!(
        kinds,
        vec![
            TokenKind::ShiftLeft,
            TokenKind::ShiftRight,
            TokenKind::Ampersand,
            TokenKind::Pipe,
            TokenKind::Caret,
            TokenKind::Tilde,
            TokenKind::StarEquals,
            TokenKind::SlashEquals,
            TokenKind::PercentEquals,
            TokenKind::ShiftLeftEquals,
            TokenKind::ShiftRightEquals,
            TokenKind::AmpersandEquals,
            TokenKind::PipeEquals,
            TokenKind::CaretEquals,
            TokenKind::Eof,
        ]
    );
}

#[test]
fn keeps_boolean_and_bitwise_symbol_tokens_distinct() {
    let kinds = token_kinds("& && | || ^ xor");

    assert_eq!(
        kinds,
        vec![
            TokenKind::Ampersand,
            TokenKind::AndAnd,
            TokenKind::Pipe,
            TokenKind::OrOr,
            TokenKind::Caret,
            TokenKind::Xor,
            TokenKind::Eof,
        ]
    );
}

#[test]
fn rejects_php_strict_equality_tokens() {
    for (source, message) in [
        (
            "echo 1 === 1;",
            "Doria uses typed `==`; `===` is not supported",
        ),
        (
            "echo 1 !== 1;",
            "Doria uses typed `!=`; `!==` is not supported",
        ),
    ] {
        let err = doriac::lex_source("test.doria", source)
            .expect_err("strict equality token should be rejected");
        assert!(
            err.iter()
                .any(|diagnostic| diagnostic.message.contains(message)),
            "expected diagnostic containing {message}, got {err:?}"
        );
    }
}
#[test]
fn lexes_future_reserved_words() {
    let kinds = token_kinds("async await spawn scope");
    assert!(matches!(kinds[0], TokenKind::Reserved(ref word) if word == "async"));
    assert!(matches!(kinds[1], TokenKind::Reserved(ref word) if word == "await"));
    assert!(matches!(kinds[2], TokenKind::Reserved(ref word) if word == "spawn"));
    assert!(matches!(kinds[3], TokenKind::Reserved(ref word) if word == "scope"));
}

#[test]
fn lexes_accepted_control_flow_keywords() {
    let kinds = token_kinds("when given finally do");
    assert!(matches!(kinds[0], TokenKind::When));
    assert!(matches!(kinds[1], TokenKind::Given));
    assert!(matches!(kinds[2], TokenKind::Finally));
    assert!(matches!(kinds[3], TokenKind::Do));
}

#[test]
fn rejected_php_operator_surfaces_have_targeted_diagnostics() {
    for (source, expected) in [
        ("2 ** 3", "`$value * $value`"),
        ("$value **= 3", "`$value * $value`"),
        ("$left <=> $right", "`Comparable`"),
        ("@$fallible", "error suppression"),
        ("`uname`", "backtick process execution"),
    ] {
        let source = SourceFile::new("test.doria", source);
        let diagnostics = Lexer::new(&source)
            .lex()
            .expect_err("retired PHP operator syntax must be rejected");
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "L0002"
                    && (diagnostic.message.contains(expected)
                        || diagnostic
                            .help
                            .as_deref()
                            .is_some_and(|help| help.contains(expected)))
            }),
            "expected targeted guidance containing {expected}, got {diagnostics:#?}"
        );
    }
}

#[test]
fn one_backtick_command_is_one_error() {
    for source in ["`uname`", r"`echo \`date\``", "`uname"] {
        let file = SourceFile::new("test.doria", format!("{source} + 1;"));
        let diagnostics = Lexer::new(&file).lex().expect_err("PHP syntax");
        assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:#?}");
        let help = diagnostics[0].help.as_deref().unwrap_or_default();
        assert!(help.contains("Command::executable"), "{help}");
    }
    let file = SourceFile::new("test.doria", "`uname`; `id`;");
    let diagnostics = Lexer::new(&file).lex().expect_err("PHP syntax");
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
}

#[test]
fn lexes_result_and_option_as_identifiers() {
    let kinds = token_kinds("Result Option");
    assert!(matches!(kinds[0], TokenKind::Identifier(ref word) if word == "Result"));
    assert!(matches!(kinds[1], TokenKind::Identifier(ref word) if word == "Option"));
}

#[test]
fn lexes_internal_keyword() {
    let kinds = token_kinds("internal writable string $name;");
    assert!(matches!(kinds[0], TokenKind::Internal));
    assert!(matches!(kinds[1], TokenKind::Writable));
}

#[test]
fn lexes_non_doria_visibility_words_as_identifiers() {
    let kinds = token_kinds("public protected private");
    assert!(matches!(kinds[0], TokenKind::Identifier(ref word) if word == "public"));
    assert!(matches!(kinds[1], TokenKind::Identifier(ref word) if word == "protected"));
    assert!(matches!(kinds[2], TokenKind::Identifier(ref word) if word == "private"));
}

#[test]
fn lexes_float_literals_with_exponents() {
    let source = SourceFile::new(
        "test.doria",
        "1e20 1E20 1.5e-3 1.5e+3 0e0 007E2 1.25 42 0..10",
    );
    let tokens = Lexer::new(&source).lex().expect("exponent literals lex");
    let literals: Vec<_> = tokens
        .iter()
        .map(|token| (&token.kind, &source.text[token.span.start..token.span.end]))
        .collect();
    for (index, text) in ["1e20", "1E20", "1.5e-3", "1.5e+3", "0e0", "007E2", "1.25"]
        .into_iter()
        .enumerate()
    {
        let (kind, span) = literals[index];
        assert!(
            matches!(kind, TokenKind::FloatLiteral(value) if value == text) && span == text,
            "expected float literal `{text}`, got {:?}",
            literals[index]
        );
    }
    assert!(matches!(literals[7].0, TokenKind::IntLiteral(value) if value == "42"));
    assert!(matches!(literals[8].0, TokenKind::IntLiteral(value) if value == "0"));
    assert!(matches!(literals[9].0, TokenKind::DotDot));
    assert!(matches!(literals[10].0, TokenKind::IntLiteral(value) if value == "10"));
}

#[test]
fn rejects_exponents_without_digits() {
    for (source, literal, mantissa) in [
        ("1e;", "1e", "1"),
        ("1E;", "1E", "1"),
        ("1e+;", "1e+", "1"),
        ("1e-;", "1e-", "1"),
        ("1.5e;", "1.5e", "1.5"),
        ("1.5E- 3;", "1.5E-", "1.5"),
        ("1e+$x;", "1e+", "1"),
        ("2else", "2e", "2"),
    ] {
        let file = SourceFile::new("test.doria", source);
        let diagnostics = Lexer::new(&file)
            .lex()
            .expect_err("an exponent without digits must be rejected");
        let [diagnostic] = diagnostics.as_slice() else {
            panic!("expected one diagnostic for {source}, got {diagnostics:#?}");
        };
        assert_eq!(diagnostic.code, "L0001", "{source}");
        assert_eq!(diagnostic.title, "Exponent Has No Digits", "{source}");
        assert_eq!(
            &source[diagnostic.span.start..diagnostic.span.end],
            literal,
            "{source}"
        );
        let help = diagnostic.help.as_deref().unwrap_or_default();
        assert!(
            help.contains(&format!("`{literal}5`")) && help.contains(&format!("`{mantissa}`")),
            "{source}: {help}"
        );
    }
}
