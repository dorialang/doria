//! Projects that use the same downloaded packages share what the packages
//! alone are compiled to.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SQUARE: &str = r#"namespace Acme\Shapes;

open class Square implements Shape
{
    function __construct(int $side) {}

    function area(): int
    {
        return $this->side * $this->side;
    }
}
"#;

const SIZE: &str = r#"namespace Acme\Shapes;

enum Size
{
    case Small;
    case Named(string $name);
}
"#;

const SHAPE: &str = r#"namespace Acme\Shapes;

interface Shape
{
    function area(): int;
}

function areaOf(Shape $shape): int
{
    return $shape->area() + 1;
}

function nameOf(Size $size): string
{
    return match ($size) {
        Size::Named($name) => $name,
        default => "small",
    };
}

function first<T>(List<T> $items): int
{
    return $items->count * 3;
}
"#;

const FIRST: &str = r#"namespace Acme\App;

use Acme\Shapes\Size;
use Acme\Shapes\Square;
use Acme\Shapes\areaOf;
use Acme\Shapes\first;
use Acme\Shapes\nameOf;
use Acme\Shapes\shapeAll;

internal class Own
{
    function __construct(int $value) {}
}

function main(): void
{
    echo "{areaOf(new Square(3))} {nameOf(Size::Named("wide"))}\n";
    echo "{first([1, 2])} {first([new Own(4)])}\n";
    workAll();
}
"#;

/// Has other declarations before those it shares with the first, and a class
/// that the package does not know behind the package's interface.
const SECOND: &str = r#"namespace Acme\App;

use Acme\Shapes\Shape;
use Acme\Shapes\Size;
use Acme\Shapes\Square;
use Acme\Shapes\areaOf;
use Acme\Shapes\first;
use Acme\Shapes\nameOf;
use Acme\Shapes\shapeAll;

internal interface Early
{
    function early(): string;
}

internal class Circle implements Shape, Early
{
    function __construct(int $radius) {}

    function area(): int
    {
        return $this->radius * $this->radius * 3;
    }

    function early(): string
    {
        return "early";
    }
}

internal class Larger extends Square
{
    function __construct() { parent::__construct(9); }
}

function main(): void
{
    let $circle = new Circle(2);
    echo "{$circle->early()} {areaOf($circle)} {areaOf(new Larger())}\n";
    echo "{areaOf(new Square(3))} {nameOf(Size::Small)}\n";
    echo "{first([1, 2])} {first([new Circle(1)])}\n";
    workAll();
}
"#;

/// Gives `program` enough functions of its own, and the package enough, to be
/// optimized in parts.
fn work(prefix: &str) -> String {
    let mut functions = String::new();
    let mut calls = String::new();
    for index in 0..60 {
        functions.push_str(&format!(
            "\nfunction {prefix}{index}(string $text, int $limit): int\n{{\n    \
             let writable $total = 0;\n    \
             for (let writable $step = 0; $step < $limit; $step++) {{\n        \
             if ($total > {index}) {{ $total += $text->byteLength; }} else {{ $total += $step; }}\n    \
             }}\n    \
             return $total;\n}}\n"
        ));
        calls.push_str(&format!(
            "    echo \"{{{prefix}{index}(\"fig\", 9) + {prefix}{index}(\"kiwi\", 5)}}\\n\";\n"
        ));
    }
    format!("{functions}\nfunction {prefix}All(): void\n{{\n{calls}}}\n")
}

struct Projects {
    folder: PathBuf,
    profile: &'static str,
}

impl Projects {
    fn new(name: &str, profile: &'static str) -> Self {
        let folder =
            std::env::temp_dir().join(format!("doriac-packages-{name}-{}", std::process::id()));
        let projects = Self { folder, profile };
        projects.write_package(&format!("{SHAPE}{}", work("shape")));
        for (project, program) in [("first", FIRST), ("second", SECOND)] {
            let program = program.replacen("    workAll();", "    workAll();\n    shapeAll();", 1);
            projects.write(project, "main.doria", &format!("{program}{}", work("work")));
            projects.write(project, "build-plan.json", &projects.plan());
        }
        projects
    }

    fn write(&self, folder: &str, name: &str, text: &str) {
        let folder = self.folder.join(folder);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(name), text).unwrap();
    }

    fn write_package(&self, text: &str) {
        for (name, text) in [("Shape", text), ("Square", SQUARE), ("Size", SIZE)] {
            self.write("package", &format!("{name}.doria"), text);
        }
    }

    fn plan(&self) -> String {
        let package = self.folder.join("package").display().to_string();
        let package = package.replace('\\', "/");
        let profile = self.profile;
        let sources = ["Shape", "Square", "Size"].map(|name| {
            format!(r#"{{ "identity": "acme/shapes:{name}.doria", "path": "{name}.doria", "scope": "main", "origin": "autoload" }}"#)
        });
        let sources = sources.join(", ");
        format!(
            r#"{{
  "schemaVersion": 1,
  "edition": "2026",
  "rootPackage": "acme/app",
  "selectedTarget": {{
    "package": "acme/app",
    "name": "app",
    "kind": "binary",
    "entrySource": "acme/app:main.doria",
    "activeScopes": ["main"]
  }},
  "packages": [
    {{
      "identity": "acme/app",
      "root": ".",
      "namespaceMappings": [{{ "prefix": "Acme\\App\\", "path": "", "scope": "main" }}],
      "sources": [{{ "identity": "acme/app:main.doria", "path": "main.doria", "scope": "main", "origin": "entry" }}],
      "dependencies": [{{ "package": "acme/shapes", "kind": "normal" }}]
    }},
    {{
      "identity": "acme/shapes",
      "root": "{package}",
      "namespaceMappings": [{{ "prefix": "Acme\\Shapes\\", "path": "", "scope": "main" }}],
      "sources": [{sources}],
      "dependencies": []
    }}
  ],
  "compiler": {{ "target": "native", "nativeProfile": "{profile}", "targetTriple": null }}
}}"#
        )
    }

    fn compile(&self, project: &str, options: &[&Path]) -> Vec<u8> {
        let project = self.folder.join(project);
        let output = project.join("app");
        let mut command = Command::new(env!("CARGO_BIN_EXE_doriac"));
        command.arg("compile").arg("--build-plan");
        command.arg(project.join("build-plan.json"));
        command.arg("--out").arg(&output).args(options);
        let result = command.output().unwrap();
        let errors = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{errors}");
        fs::read(&output).unwrap()
    }

    /// Compiles `project` with results saved, checks that it is the same
    /// executable as without, and gives the size of the project's own results.
    fn check(&self, project: &str, shared: bool) -> usize {
        let fresh = self.compile(project, &[]);
        let own = self.folder.join(project).join("saved");
        let packages = self.packages();
        let mut options = vec![Path::new("--saved-results"), &own];
        if shared {
            options.extend([Path::new("--saved-package-results"), &packages]);
            options.extend(["--downloaded-package", "acme/shapes"].map(Path::new));
        }
        assert!(self.compile(project, &options) == fresh, "{project}");
        let size = files(&own)[0].1.len();
        assert!(self.compile(project, &options) == fresh, "{project} again");
        size
    }

    fn packages(&self) -> PathBuf {
        self.folder.join("packages")
    }
}

impl Drop for Projects {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.folder);
    }
}

fn files(folder: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = (fs::read_dir(folder).unwrap())
        .map(|file| file.unwrap())
        .map(|file| {
            let name = file.file_name().into_string().unwrap();
            (name, fs::read(file.path()).unwrap())
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}

fn check_sharing(projects: &Projects) {
    let alone = projects.check("second", false);
    projects.check("first", true);
    let after_first = files(&projects.packages());
    assert_eq!(after_first.len(), 1);
    assert!(after_first[0].0.starts_with("acme.shapes-"));
    // The second finds everything of the package but what it adds itself.
    fs::remove_dir_all(projects.folder.join("second").join("saved")).unwrap();
    let own = projects.check("second", true);
    assert!(own * 4 < alone * 3, "{own} of {alone} bytes are its own");
    let after_second = files(&projects.packages());
    let (first, second) = (after_first[0].1.len(), after_second[0].1.len());
    assert!(second * 10 < first * 13, "{first} bytes became {second}");
    // The first still has all it needs.
    projects.check("first", true);
    assert!(files(&projects.packages()) == after_second);
    // Another version of the package.
    let other = format!("{SHAPE}{}", work("shape")).replace("area() + 1", "area() + 2");
    projects.write_package(&other);
    projects.check("second", true);
    projects.check("first", true);
}

#[test]
fn a_second_project_uses_what_the_first_compiled_of_a_package() {
    check_sharing(&Projects::new("fast", "fast"));
}

#[test]
#[cfg(feature = "llvm-backend")]
fn a_second_project_uses_what_the_first_optimized_of_a_package() {
    check_sharing(&Projects::new("release", "release"));
}

#[test]
fn a_package_folder_that_cannot_be_written_does_not_stop_a_build() {
    let projects = Projects::new("refused", "fast");
    fs::write(projects.packages(), "a file").unwrap();
    projects.check("first", true);
}
