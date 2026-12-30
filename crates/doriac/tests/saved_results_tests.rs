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

/// The program with enough code to be optimized in parts.
#[cfg(feature = "llvm-backend")]
fn large_program() -> String {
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
    let main = PROGRAM.rfind("    let writable $cellar").unwrap();
    format!("{}{calls}{}{functions}", &PROGRAM[..main], &PROGRAM[main..])
}

#[test]
fn a_rebuild_after_an_edit_gives_the_executable_of_a_fresh_build() {
    check_edits(&Project::new("edits", &[]), PROGRAM);
}

#[test]
#[cfg(feature = "llvm-backend")]
fn an_optimized_rebuild_after_an_edit_gives_the_executable_of_a_fresh_build() {
    check_edits(
        &Project::new("optimized-edits", &["--release"]),
        &large_program(),
    );
}

fn check_edits(project: &Project, program: &str) {
    project.check("the first build", program);
    project.file();
    let edits = [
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
    for (edit, from, to) in edits {
        let edited = program.replacen(from, to, 1);
        assert_ne!(edited, program, "{edit}");
        project.check(edit, &edited);
    }
    project.check("going back", program);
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
        &large_program(),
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
