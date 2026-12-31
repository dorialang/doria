//! A build that uses saved results gives the executable of a build without.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Project {
    directory: PathBuf,
    options: &'static [&'static str],
}

impl Project {
    fn new(name: &str, options: &'static [&'static str]) -> Self {
        let directory =
            std::env::temp_dir().join(format!("doriac-saved-{name}-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        Self { directory, options }
    }

    fn saved(&self) -> PathBuf {
        self.directory.join("saved")
    }

    fn compile(&self, source: &str, saved: Option<&Path>) -> Vec<u8> {
        let input = self.directory.join("main.doria");
        let output = self.directory.join("main");
        fs::write(&input, source).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_doriac"));
        command.arg("compile").arg(&input).arg("--out").arg(&output);
        command.args(self.options);
        if let Some(saved) = saved {
            command.arg("--saved-results").arg(saved);
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        fs::read(&output).unwrap()
    }

    /// Compiles `source` with and without the saved results.
    fn check(&self, edit: &str, source: &str) {
        let fresh = self.compile(source, None);
        let rebuilt = self.compile(source, Some(&self.saved()));
        assert!(rebuilt == fresh, "the rebuild differs after: {edit}");
        let again = self.compile(source, Some(&self.saved()));
        assert!(again == fresh, "an unchanged rebuild differs after: {edit}");
    }

    fn file(&self) -> PathBuf {
        let mut files = (fs::read_dir(self.saved()).unwrap()).map(|file| file.unwrap().path());
        let file = files.next().expect("a build saves its results");
        assert_eq!(files.next(), None);
        file
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

const PROGRAM: &str = r#"
class Full implements Error
{
    function __construct(string $message) {}
}

open class Shelf
{
    function __construct(take writable List<string> $names, int $room) {}

    writable function add(string $name): void throws Full
    {
        if ($this->names->count >= $this->room) {
            throw new Full("no room for {$name}");
        }
        $this->names->add($name);
    }

    open function label(): string
    {
        return "shelf of {$this->names->count}";
    }
}

class Cellar extends Shelf
{
    function __construct(parameter int $rows, parameter int $size)
    {
        parent::__construct([], $size * $rows);
    }

    override function label(): string
    {
        return "cellar of {$this->names->count}";
    }
}

function longest(List<string> $names): string
{
    let writable $longest = "";
    foreach ($names as string $name) {
        if ($name->length > $longest->length) {
            $longest = $name;
        }
    }
    return $longest;
}

function describe(Shelf $shelf, int $times): string
{
    let $twice = fn(int $value) => $value * 2;
    return "{$shelf->label()} x{$twice($times)}";
}

function main(): void
{
    let writable $cellar = new Cellar(1, 2);
    try {
        $cellar->add("apples");
        $cellar->add("pears");
        $cellar->add("plums");
    } catch (Full $error) {
        echo "{$error->message}\n";
    }
    echo "{describe($cellar, 3)}\n";
    echo "{longest(["fig", "banana", "kiwi"])}\n";
}
"#;

/// Declarations that functions read without naming all of them: the types
/// that a replaced view may be stored as, and the enums a `mixed` value holds.
const DECLARATIONS: &str = r#"
interface Shape
{
    function area(): int;
}

class Square implements Shape
{
    function __construct(int $side) {}

    function area(): int
    {
        return $this->side * $this->side;
    }
}

open class Animal
{
    function __construct(string $name) {}

    open function legs(): int
    {
        return 0;
    }
}

class Dog extends Animal
{
    function __construct(parameter string $name)
    {
        parent::__construct($name);
    }

    override function legs(): int
    {
        return 4;
    }
}

enum Size
{
    case Small;
    case Named(string $name);
}

class Counter
{
    static writable int $count = 1;
}

function replaceShape(writable Shape $shape): void
{
    $shape = new Square(2);
}

function replaceAnimal(writable Animal $animal): void
{
    $animal = new Animal("none");
}

function viewed(): ?Shape
{
    return new Square(4);
}

function areaOf(?Shape $shape): int
{
    let $area = $shape?->area();
    return $area ?? 0;
}

function legsOf(?Animal $animal): int
{
    let $legs = $animal?->legs();
    return $legs ?? 0;
}

function keep(take mixed $value): int
{
    List<mixed> $kept = [$value];
    return $kept->count;
}

function sizeOf(Size $size): string
{
    return match ($size) {
        Size::Named($name) => $name,
        default => "small",
    };
}

function half(int $value): int
{
    return $value / 2;
}

function main(): void
{
    writable Shape $shape = new Square(3);
    replaceShape($shape);
    writable Animal $animal = new Dog("rex");
    replaceAnimal($animal);
    Counter::count = Counter::count + keep("text");
    echo "{$shape->area()} {$animal->legs()} {$animal->name} {Counter::count}\n";
    ?Shape $viewed = viewed();
    ?Animal $seen = new Dog("fido");
    echo "{areaOf($viewed)} {areaOf(null)} {legsOf($seen)}\n";
    echo "{sizeOf(Size::Named("wide"))} {keep(Size::Small)} {half(9)}\n";
}
"#;

/// `program` with enough code to be optimized in parts.
#[cfg(feature = "llvm-backend")]
fn enlarged(program: &str) -> String {
    let mut functions = String::new();
    let mut calls = String::new();
    for index in 0..20 {
        functions.push_str(&format!(
            "\nfunction count{index}(string $text, int $limit): int\n{{\n    \
             let writable $total = 0;\n    \
             for (let writable $step = 0; $step < $limit; $step++) {{\n        \
             if ($total > {index}) {{ $total += $text->byteLength; }} else {{ $total += $step; }}\n    \
             }}\n    \
             return $total;\n}}\n"
        ));
        calls.push_str(&format!(
            "    echo \"{{count{index}(\"fig\", 9) + count{index}(\"kiwi\", 5)}}\\n\";\n"
        ));
    }
    let start = "function main(): void\n{\n";
    let main = program.find(start).unwrap() + start.len();
    format!("{}{calls}{}{functions}", &program[..main], &program[main..])
}

#[test]
fn a_rebuild_after_an_edit_gives_the_executable_of_a_fresh_build() {
    check_edits(&Project::new("edits", &[]), PROGRAM, EDITS);
}

#[test]
fn a_rebuild_after_a_changed_declaration_gives_the_executable_of_a_fresh_build() {
    let project = Project::new("declarations", &[]);
    check_edits(&project, DECLARATIONS, DECLARATION_EDITS);
}

#[test]
#[cfg(feature = "llvm-backend")]
fn an_optimized_rebuild_after_an_edit_gives_the_executable_of_a_fresh_build() {
    check_edits(
        &Project::new("optimized-edits", &["--release"]),
        &enlarged(PROGRAM),
        EDITS,
    );
}

#[test]
#[cfg(feature = "llvm-backend")]
fn an_optimized_rebuild_after_a_changed_declaration_gives_the_executable_of_a_fresh_build() {
    check_edits(
        &Project::new("optimized-declarations", &["--release"]),
        &enlarged(DECLARATIONS),
        DECLARATION_EDITS,
    );
}

const EDITS: &[(&str, &str, &str)] = &[
    ("a statement", "$longest = $name;", "$longest = $name; echo \"!\";"),
    ("a literal", "\"no room for {$name}\"", "\"no space for {$name}\""),
    ("lines above every function", "class Full", "// a comment\n\n\nclass Full"),
    ("a function added first", "class Full", "function first(): int { return 1; }\n\nclass Full"),
    ("a class added first", "class Full", "class First\n{\n    function __construct(string $name) {}\n}\n\nclass Full"),
    ("a function of the same name in a class", "open function label", "function longest(): int { return 0; }\n\n    open function label"),
    ("a property that moves the others", "open class Shelf\n{", "open class Shelf\n{\n    int $height = 7;"),
    ("a closure", "int $value) => $value * 2", "int64 $value) => $value * 3"),
    ("a class that loses its override", "override function label(): string\n    {\n        return \"cellar of {$this->names->count}\";\n    }", ""),
    ("an Error thrown before the others", "open class Shelf", "function early(int $n): void throws Full { if ($n > 90) { throw new Full(\"early\"); } }\nopen class Shelf"),
    ("a parameter", "int $times): string\n{", "int $times, bool $loud = false): string\n{"),
    ("a closure before the others", "function longest(", "function other(): int { let $f = fn(int $n) => $n + 1; return $f(1); }\nfunction longest("),
    ("a new collection type", "echo \"{describe", "let $sizes = [1.5, 2.5]; echo \"{$sizes->count}\\n\"; echo \"{describe"),
];

const DECLARATION_EDITS: &[(&str, &str, &str)] = &[
    ("a class added before the others", "class Square implements Shape", "class First\n{\n    function __construct(string $name) {}\n}\n\nclass Square implements Shape"),
    ("a class used after the others", "function main(): void\n{", "class Last\n{\n    function __construct(string $name) {}\n}\n\nfunction main(): void\n{\n    echo \"{new Last(\"last\")->name}\\n\";"),
    ("a class that gains a property", "(int $side) {}", "(int $side, string $label = \"square\") {}"),
    ("a property of another type", "(string $name) {}\n\n    open", "(string $name, int8 $age = 3) {}\n\n    open"),
    ("a changed return type", "half(int $value): int\n{\n    return $value / 2;", "half(int $value): string\n{\n    return \"half of {$value}\";"),
    ("a changed parameter", "function sizeOf(Size $size)", "function sizeOf(Size $size, int $unused = 5)"),
    ("a new implementer", "open class Animal", "class Circle implements Shape\n{\n    function area(): int\n    {\n        return 7;\n    }\n}\n\nopen class Animal"),
    ("a new subclass", "enum Size", "class Bird extends Animal\n{\n    function __construct()\n    {\n        parent::__construct(\"bird\");\n    }\n\n    override function legs(): int\n    {\n        return 2;\n    }\n}\n\nenum Size"),
    ("a new type behind a borrowed view", "function viewed(): ?Shape\n{\n    return new Square(4);", "class Oblong implements Shape\n{\n    function __construct(int $width, int $height) {}\n\n    function area(): int\n    {\n        return $this->width * $this->height;\n    }\n}\n\nfunction viewed(): ?Shape\n{\n    return new Oblong(4, 5);"),
    ("a subclass with a property", "class Dog extends Animal\n{", "class Dog extends Animal\n{\n    int $age = 6;"),
    ("a class that is open", "class Square implements Shape", "open class Square implements Shape"),
    ("a new interface", "interface Shape", "interface Named\n{\n    function name(): string;\n}\n\ninterface Shape"),
    ("a class with another method", "class Square implements Shape\n{", "class Square implements Shape\n{\n    function sides(): int\n    {\n        return 4;\n    }\n"),
    ("a new enum with a payload", "enum Size", "enum Early\n{\n    case Held(List<string> $values);\n    case Empty;\n}\n\nenum Size"),
    ("an enum with another case", "case Small;", "case Large(int $width, string $unit);\n    case Small;"),
    ("a static of another value", "$count = 1;", "$count = 5;"),
    ("a static before the others", "static writable int $count", "static writable string $name = \"n\";\n    static writable int $count"),
];

fn check_edits(project: &Project, program: &str, edits: &[(&str, &str, &str)]) {
    project.check("the first build", program);
    project.file();
    for (edit, from, to) in edits {
        let edited = program.replacen(from, to, 1);
        assert_ne!(edited, program, "{edit}");
        project.check(edit, &edited);
        // The declarations that the edit added are removed again.
        project.check(&format!("going back from {edit}"), program);
    }
}

#[test]
fn damaged_results_only_cost_the_work_they_would_have_saved() {
    check_damage(&Project::new("damage", &[]), PROGRAM);
}

#[test]
#[cfg(feature = "llvm-backend")]
fn damaged_optimized_results_only_cost_the_work_they_would_have_saved() {
    check_damage(
        &Project::new("optimized-damage", &["--release"]),
        &enlarged(PROGRAM),
    );
}

fn check_damage(project: &Project, program: &str) {
    let fresh = project.compile(program, None);
    project.compile(program, Some(&project.saved()));
    let file = project.file();
    let whole = fs::read(&file).unwrap();
    let mut damaged = vec![Vec::new(), b"something else".to_vec()];
    damaged.extend([1, 2, 5].map(|part| whole[..whole.len() * part / 6].to_vec()));
    damaged.extend([1, 2, 3, 5].map(|part| {
        let mut bytes = whole.clone();
        bytes[whole.len() * part / 6] ^= 0x55;
        bytes
    }));
    for bytes in damaged {
        fs::write(&file, bytes).unwrap();
        assert!(project.compile(program, Some(&project.saved())) == fresh);
        assert!(fs::read(project.file()).unwrap().len() == whole.len());
    }
}

#[test]
fn a_directory_that_cannot_be_written_does_not_stop_a_build() {
    let project = Project::new("refused", &[]);
    let occupied = project.directory.join("occupied");
    fs::write(&occupied, "a file").unwrap();
    let fresh = project.compile(PROGRAM, None);
    assert!(project.compile(PROGRAM, Some(&occupied.join("saved"))) == fresh);
}
