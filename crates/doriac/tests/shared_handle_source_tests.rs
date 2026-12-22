//! Every place that can supply a shared-ownership handle supplies every kind of
//! handle: strong and weak references of both families, and access objects.

struct Handle {
    name: &'static str,
    family: &'static str,
    ty: &'static str,
    make: &'static str,
    /// What a consumer does with a present handle.
    operation: &'static str,
}

const HANDLES: [Handle; 6] = [
    Handle {
        name: "readonly strong",
        family: "SharedReference",
        ty: "SharedReference<Leaf>",
        make: "$s->share()",
        operation: "share()",
    },
    Handle {
        name: "readonly weak",
        family: "SharedReference",
        ty: "WeakReference<Leaf>",
        make: "$s->createWeakReference()",
        operation: "acquire()",
    },
    Handle {
        name: "writable strong",
        family: "WritableSharedReference",
        ty: "WritableSharedReference<Leaf>",
        make: "$s->share()",
        operation: "share()",
    },
    Handle {
        name: "writable weak",
        family: "WritableSharedReference",
        ty: "WritableWeakReference<Leaf>",
        make: "$s->createWeakReference()",
        operation: "acquire()",
    },
    Handle {
        name: "readonly access",
        family: "WritableSharedReference",
        ty: "ReadonlySharedReferenceAccess<Leaf>",
        make: "$s->acquireReadonlyAccess()",
        operation: "size",
    },
    Handle {
        name: "writable access",
        family: "WritableSharedReference",
        ty: "WritableSharedReferenceAccess<Leaf>",
        make: "(new WritableSharedReference(new Leaf()))->acquireWritableAccess()",
        operation: "size",
    },
];

/// Statements that read a handle, the expression that supplies it, whether that
/// expression is nullable, and whether the handle is present. `H` is the handle
/// type and `M` makes one.
const SOURCES: &[(&str, &str, bool, bool)] = &[
    ("", "M", false, true),
    ("let $b = new Box(M, null);", "$b->handle", false, true),
    ("let $b = new Box(M, M);", "$b->maybe", true, true),
    ("let $b = new Box(M, null);", "$b->maybe", true, false),
    ("let $b = box(M, null, true);", "$b?->handle", true, true),
    ("let $b = box(M, null, false);", "$b?->handle", true, false),
    ("let $b = box(M, M, true);", "$b?->maybe", true, true),
    ("let $b = new Box(M, null);", "$b->get()", false, true),
    ("let $b = new Box(M, M);", "$b->getMaybe()", true, true),
    ("let $b = box(M, null, true);", "$b?->get()", true, true),
    ("let $b = box(M, M, true);", "$b?->getMaybe()", true, true),
    ("", "make($s)", false, true),
    ("", "makeMaybe($s, true)", true, true),
    ("", "makeMaybe($s, false)", true, false),
    ("", "Maker::make($s)", false, true),
    ("", "Maker::makeMaybe($s)", true, true),
    ("let $f = fn() with ($s) => M;", "$f()", false, true),
    ("let $l = [M];", "$l[0]", false, true),
    ("H[] $l = [M];", "$l[0]", false, true),
    ("List<?H> $l = [null, M];", "$l[1]", true, true),
    ("List<?H> $l = [null, M];", "$l[0]", true, false),
    ("let $l = [M];", "$l->first", true, true),
    ("let $l = [M, M];", "$l->last", true, true),
    ("let writable $l = [M];", "$l->pop()", true, true),
    ("let writable $l = [M];", "$l->removeAt(0)", false, true),
    ("writable List<?H> $l = [M];", "$l->removeAt(0)", true, true),
    ("let $d = [\"a\" => M];", "$d[\"a\"]", false, true),
    ("let $d = [\"a\" => M];", "$d->get(\"a\")", true, true),
    ("let $d = [\"a\" => M];", "$d->get(\"b\")", true, false),
    (
        "Dictionary<string, ?H> $d = [\"a\" => M];",
        "$d->get(\"a\")",
        true,
        true,
    ),
    (
        "let writable $d = [\"a\" => M];",
        "$d->remove(\"a\")",
        true,
        true,
    ),
    ("", "(yes() ? M : M)", false, true),
    ("", "(match (1) { 1 => M, default => M })", false, true),
    (
        "let $b = new Box(M, null); let $k = M;",
        "($b->maybe ?? $k)",
        false,
        true,
    ),
    ("", "(makeMaybe($s, false) ?? M)", false, true),
];

fn program(handle: &Handle) -> (String, String) {
    let mut functions = String::new();
    let mut calls = String::new();
    let mut expected = String::new();
    let read = |value: &str, nullable: bool| {
        let safe = if nullable { "?" } else { "" };
        if nullable || handle.operation == "acquire()" {
            format!(
                "let $used = {value}{safe}->{}; show($used != null);",
                handle.operation
            )
        } else {
            format!("let $used = {value}->{}; show(true);", handle.operation)
        }
    };
    for (index, (setup, value, nullable, present)) in SOURCES.iter().enumerate() {
        functions.push_str(&format!(
            "function source{index}(FAMILY<Leaf> $s): void {{ {setup} {} }}\n",
            read(value, *nullable)
        ));
        calls.push_str(&format!("echo \"{index} \"; source{index}($s);\n"));
        expected.push_str(&format!(
            "{index} {}\n",
            if *present { "yes" } else { "no" }
        ));
    }
    functions.push_str(&format!(
        "function inspect(H $h): void {{ {} }}
function inspectMaybe(?H $h): void {{ {} }}
function each(FAMILY<Leaf> $s): void
{{
    let $l = [M];
    foreach ($l as H $h) {{ {} }}
    List<?H> $m = [M, null];
    foreach ($m as ?H $h) {{ {} }}
    let writable $b = new Box(M, null);
    $b->maybe = M;
    inspect($b->handle);
    inspectMaybe($b->maybe);
    inspectMaybe($b->handle);
}}\n",
        read("$h", false),
        read("$h", true),
        read("$h", false),
        read("$h", true),
    ));
    expected.push_str("yes\nyes\nno\nyes\nyes\nyes\n");
    let construct = if handle.family == "SharedReference" {
        "shared new Leaf()"
    } else {
        "new WritableSharedReference(new Leaf())"
    };
    let source = format!(
        r#"
class Leaf {{ int $size = 1; }}
class Box
{{
    function __construct(take H $handle, take writable ?H $maybe) {{}}
    function get(): H {{ return $this->handle; }}
    function getMaybe(): ?H {{ return $this->maybe; }}
}}
class Maker
{{
    static function make(FAMILY<Leaf> $s): H {{ return M; }}
    static function makeMaybe(FAMILY<Leaf> $s): ?H {{ return M; }}
}}
function box(take H $handle, take ?H $maybe, bool $present): ?Box
{{
    if (!$present) {{ return null; }}
    return new Box($handle, $maybe);
}}
function make(FAMILY<Leaf> $s): H {{ return M; }}
function makeMaybe(FAMILY<Leaf> $s, bool $present): ?H
{{
    if (!$present) {{ return null; }}
    return M;
}}
function yes(): bool {{ return true; }}
function show(bool $value): void {{ echo $value ? "yes\n" : "no\n"; }}
{functions}
function main(): void
{{
let $s = {construct};
{calls}each($s);
}}
"#
    );
    let source = replace_word(&source, "H", handle.ty);
    let source = replace_word(&source, "M", handle.make);
    (replace_word(&source, "FAMILY", handle.family), expected)
}

fn replace_word(source: &str, word: &str, replacement: &str) -> String {
    let boundary = |c: Option<char>| !c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(at) = rest.find(word) {
        let end = at + word.len();
        let before = rest[..at].chars().next_back().or(out.chars().next_back());
        out.push_str(&rest[..at]);
        let whole = boundary(before) && boundary(rest[end..].chars().next());
        out.push_str(if whole { replacement } else { word });
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[test]
fn every_source_supplies_every_handle() {
    for handle in &HANDLES {
        let (source, expected) = program(handle);
        let program = doriac::lower_source_to_mir("handles.doria", &source)
            .unwrap_or_else(|error| panic!("{}: {error:#?}\n{source}", handle.name));
        let output = doriac::mir_interpreter::interpret(&program)
            .unwrap_or_else(|error| panic!("{}: {error:?}", handle.name));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "{}",
            handle.name
        );
        doriac::codegen_cranelift::lower_mir_to_object(&program)
            .unwrap_or_else(|error| panic!("{}: Cranelift: {error:?}", handle.name));
        #[cfg(feature = "llvm-backend")]
        doriac::codegen_llvm::lower_mir_to_object(&program)
            .unwrap_or_else(|error| panic!("{}: LLVM: {error:?}", handle.name));
    }
}

#[test]
fn a_class_keeps_its_own_methods_named_like_handle_operations() {
    let source = r#"
class Job
{
    function share(): string { return "own share"; }
    function acquire(): ?string { return "own acquire"; }
}
class Pool
{
    function acquire(): SharedReference<Job> { return shared new Job(); }
}
function main(): void
{
    let $job = new Job();
    echo "{$job->share()} {$job->acquire() ?? "none"}\n";
    let $pooled = (new Pool())->acquire();
    let $second = $pooled->share();
    echo "{$second->acquire() ?? "none"}\n";
}
"#;
    let program = doriac::lower_source_to_mir("own-methods.doria", source).expect("lowers");
    let output = doriac::mir_interpreter::interpret(&program).expect("runs");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "own share own acquire\nown acquire\n"
    );
}
