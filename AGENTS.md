# AGENTS.md

## What this document is

Durable guidance for working on Doria: identity, guardrails, language laws, and working discipline that should hold for most of the codebase's lifetime, barring a deliberate philosophical or strategic change.

It is **not** a status tracker. Stage completion, sequencing, acceptance criteria, and the currently supported native surface live in `docs/doria-end-to-end-plan.md` and the internal pipeline notes kept outside this repository. Do not duplicate them here — a rule that names a stage number or a completion state goes stale, and a stale rule in the file agents read first is worse than no rule.

Where sequencing genuinely matters to a rule, express it as a **dependency**, not a stage number: "migrates to declared `throws` when checked errors land" survives renumbering and re-planning; "at Stage 29" does not.

## Agent Response Discipline

Read and follow [`AGENT_RESPONSE_DISCIPLINE.md`](AGENT_RESPONSE_DISCIPLINE.md) before interacting with Andrew. It is binding project guidance, not optional style advice.

In particular:

- Do not infer a technical knowledge gap merely because Andrew asks for clarification or project status. He is managing several technically dense projects and may be recovering context rather than asking for introductory teaching.
- For stage, slice, beat, dependency, and implementation-status questions, report what has landed, what remains missing or deferred, and which stage, decision, or repository owns the remainder. Stop there unless Andrew asks for rationale, tradeoffs, a walkthrough, or simpler terms.
- Do not use corrective or beginner-teaching framing such as “X does not automatically happen merely because Y exists,” “you need to understand,” “obviously,” or wording that implies Andrew should already have known or failed to understand a foundational point.
- Answer the literal question at the level requested. Do not speculate about why it was asked, restate supplied premises unnecessarily, or expand into adjacent fundamentals without request.
- If Andrew corrects the tone, apologize directly, do not defend intent, and update durable guidance when the correction establishes a reusable rule.

## Project

Doria is a compiled programming language for native applications, command-line tools, services, games, and systems software. The compiler is `doriac`, and the current `doriac` is a Rust bootstrap compiler. The native backend and standalone native executables are the primary product target. PHP is only an optional compatibility, migration, debugging, and inspection backend.

A strategic early goal is **self-hosting**: as Doria matures, more of `doriac` should be written in Doria itself. Rust is the bootstrap implementation language, not the permanent identity of the compiler.

Doria is intended for native CLI tools, native desktop applications, game tooling, game engines, graphics/media work, C-library bindings, and future raylib bindings.

The accepted native backend strategy is dual-profile:

```text
Fast native profile       -> Cranelift
Optimized native profile  -> LLVM
```

The fast profile is for local development feedback and smoke builds. The optimized profile is for release/shipping builds. Both profiles must preserve the same Doria-visible semantics for supported code.

Doria may intentionally support features PHP cannot express directly, including executable instance property initializers and richer attribute/metadata expressions. PHP backend limitations must not define Doria semantics.

Doria may eventually include a PHP-to-Doria migration converter, but that converter is a migration tool, not the Doria parser and not the core compiler identity.

The accepted project-tool name is Baton. Baton is the planned user-facing project, package, build, and application orchestration tool. `doriac` remains the compiler.

`dorialang/baton-php` is a disposable UX and distribution bootstrap. It exists
to exercise and freeze Baton's observable contracts, not to become the
permanent product implementation. Production Baton is rewritten in Doria in
the clean `dorialang/baton` repository, parity-gated against the bootstrap, and
ships without a Baton PHAR, Composer, or a private PHP runtime. No unsuffixed
toolchain release may ship before that native cutover is complete.

## Repositories and roles

- `doria` is the compiler repository and the subject of these instructions.
- `doria-website` is a separate repository. It hosts the documentation site and a playground that invokes `doriac` against user source, plus per-stage examples used for acceptance testing. Do not modify, clone, scaffold, or make assumptions about it from compiler work.
- Playground acceptance testing has repeatedly found language-design gaps before implementation calcified them. When a compiler change alters an accepted surface, report it as an "Invalidated elsewhere" item so the website can follow. Do not schedule website work from a compiler prompt.
- A compiler change to a public type, intrinsic, standard-library module/member, namespace, ownership rule, return value, or failure contract invalidates the website's versioned guide and API reference. Name both documentation surfaces in "Invalidated elsewhere" even when the website update is deliberately handled as separate work; do not report only the playground impact.
- Any change to a built-in type, primitive companion, interface, trait, enum, function, constant, constructor, property, method, parameter name, return contract, ownership mode, or failure contract must update `docs/stdlib-reference.md` and the matching `doria-website/src/Docs/Api/Content/<release>/` entries in the same synchronization beat. The compiler and website CI workflows compare the website release lock with this inventory; refresh the lock only after reviewing and updating the reference pages.
- `doria-language-server` is a separate repository that is **in scope for compiler work**, unlike `doria-website`, and pins `doriac` by git revision in its root `Cargo.toml`. Never infer where its checkout lives; developers and automation provide its path explicitly. Because it restates language facts in hover text, diagnostics, and highlighting, it goes stale the moment a stage lands — and a stale language server tells the user their valid code is wrong, which is worse than no language server. "Coordinate" means **complete the required work with the tooling agent in the same beat and verify the result**, not merely mention it in a report or take over that agent's work. See "Language-server sweep".
- Andrew is the language designer and sole developer. He reviews and approves before anything advances.

### Agent coordination

The compiler agent owns compiler work. Existing specialist agents own tooling,
website issues, and debugging/experimentation. Coordinate with those agents when
work overlaps: identify the existing task and agree ownership before editing
shared files. Exchange concrete repros, affected contracts, commit identities,
and validation evidence. Preserve each other's work and avoid duplicate fixes.
Notify the website agent of relevant compiler changes without taking over its
repository. A handoff is not proof of completion; verify required integration
before reporting the compiler beat complete.

## Non-negotiable engineering guardrails

- Correctness and accuracy outrank quick demos, fast runnable output, and compatibility shortcuts.
- Design Doria as a native-first language even when a native backend slice is not yet implemented.
- Do not choose syntax, type rules, runtime behavior, standard-library shape, or IR structure because it is easier for the PHP backend.
- Use PHP-shaped syntax, vocabulary, and spelling by default when the choice is only surface familiarity. Stop and ask only when the choice affects Doria-visible semantics, safety, memory/runtime behavior, ABI/layout, Cranelift/LLVM conformance, backend independence, ownership/lifetime behavior, or a costly-to-reverse public design.
- Do not treat generated PHP as a semantic oracle. It is backend output, not the definition of Doria.
- Do not silently import behavior from PHP, Rust, JavaScript, C, C++, or any backend/runtime ecosystem.
- If implementation hits a language-design fork not explicitly settled by `SPEC.md`, `docs/decisions/`, or the current task prompt, stop and ask Andrew.
- A permanent language rejection must cite accepted language authority. An accepted-but-unimplemented feature must be described as an implementation boundary, not as invalid Doria. Never promote an early stage's temporary soundness fence into a language rule merely because the required analysis had not landed yet.
- When stopping for a design decision, report the question, viable options, tradeoffs, affected files, and a recommendation clearly marked as a recommendation.
- Do not implement a workaround that makes the current backend pass while leaving Doria semantics ambiguous.
- Prefer clear unsupported-feature diagnostics over permissive behavior that may become wrong.
- Treat diagnostics as a public language interface. Follow
  `docs/diagnostic-style.md`: user-facing headings, prefixes, and titles are
  Title Case; explanations use plain Doria vocabulary; every source location
  and suggested edit stays structured. Do not make a consumer parse rendered
  terminal prose.
- The compiler-owned `Diagnostic` is the sole public model for compile-time
  findings and runtime outcomes. Built-in panics use catalogued `P` codes,
  source-identified byte spans, and the same human, concise, and JSON
  presentations as compilation diagnostics. Human panic output uses `Where`
  and `Call Path`, never `Stack Trace`; native runtime records are private ABI
  transport, not another diagnostic model. Future unhandled checked errors
  must extend this same runtime-outcome foundation while preserving their
  cleanup and status-70 semantics.
- Add every new diagnostic code to the compiler catalogue and run
  `php scripts/check_diagnostic_style.php`. Automatic editor actions are limited
  to machine-applicable fixes; requires-review and informational fixes remain
  guidance.
- Backend, external-tool, and internal failures must cross public boundaries as
  structured diagnostics. Preserve complete developer details without exposing
  raw tool output, Rust panic text, or backtraces by default.
- Preserve the ability to lower Doria to native code safely, even if the immediate task only touches frontend code or a compatibility backend.
- Do not silently rename or replace Baton.
- Do not claim Baton is implemented in compiler status, pipeline, or direct
  compiler documentation until it exists. This is not a website-content rule:
  `doria-website` is the completed-language BDD/UAT authority and must present
  Baton as the finished public project tool. Never downgrade that target-state
  website or its examples to match current implementation lag.
- Do not turn Baton into a separate compiler or semantic authority.
- Do not present `doriac check` as a mandatory public workflow stage.
- Public onboarding uses write/build/run.
- Compiler-oriented documentation may still document direct `doriac` commands.
- If Baton design encounters an unresolved product or language fork, stop and ask Andrew.

## Build artifact storage

- Cargo does not garbage-collect old project artifacts. Use `php scripts/validate_work_unit.php` for canonical local validation; it reports allocated target size before and after the run.
- The validator keeps reusable caches, isolates the LLVM feature graph under `target/llvm-backend`, and reclaims through `cargo clean --target-dir` only when cache identity changes, free space is critically low, or the managed target exceeds 15 GiB. Do not replace this with disposable per-run targets: repeated cold builds increase SSD writes.
- Use `DORIA_VALIDATION_TARGET_DIR` or `--target-dir` to place the managed cache on another volume. A custom target must be dedicated to this checkout: the validator records ownership and rejects roots, repository ancestors, and nonempty unowned shared caches before cleanup. Repository layout and platform-specific absolute paths must never be assumed.
- `php scripts/check_cargo_target_size.php` remains the non-destructive size probe. Use `php scripts/validate_work_unit.php --reclaim` for an intentional manual reclamation; do not remove `target/` recursively.
- For selective reclamation, inspect `php scripts/validate_work_unit.php --reclaim-obsolete --plan`, then apply the exact reviewed `planId` with `--reclaim-obsolete --approve-plan <planId>`. It reclaims superseded stale workspace test executables and stale completed-link test objects from checked Cargo dependency records. It preserves libraries, incremental data, retained executables, installed tools and unrecognized files; coordinate with build owners first. An aggregate storage ceiling never authorizes clearing healthy caches, and insufficient reclaimable space leaves builds on hold.
- Keep dev and test debug information at line-table level, dependency debug information disabled, and test incremental compilation disabled unless Andrew explicitly accepts the storage tradeoff.
- For verified interrupted test compilations, inspect `--reclaim-interrupted --plan` and apply with `--reclaim-interrupted --approve-plan <planId>`. This separate mode requires checked workspace metadata, a retained executable, an empty completion marker and a matching invocation record. It preserves older or unrecognized objects and rejects changed proofs, held build locks and active consumers.

## Decision triage

Stop and ask Andrew only when a decision affects one or more of:

- Doria-visible language semantics
- safety or memory guarantees
- ABI or externally observable data layout
- Cranelift/LLVM conformance
- public APIs that would be costly to reverse
- syntax, type conversions, ownership, destruction, or runtime behavior

For reversible implementation details:

- choose the simplest correct backend-independent option
- explicitly record the assumption
- test it
- proceed without blocking

At completion, report assumptions made and critical decisions encountered. If no critical decision requires Andrew's input, say so directly.

## Blast radius

Every change reports what it invalidates elsewhere, under a field named "Invalidated elsewhere". An empty answer is a claim that can be checked; a missing field is a step that was silently skipped. This applies equally to compiler code, `SPEC.md`, decision records, the end-to-end plan, editor fixtures, examples, and agent prompts.

The procedure is deliberately mechanical, because judgment is what fails here. Global thinking that happens when a connection feels interesting is unreliable exactly when the connection is merely load-bearing.

- Before an edit, grep the fact being changed: its old value, its siblings, its dependents. The question is "what else in the system asserts this?", never "does this line need fixing?".
- After an edit, grep for what the edit just made false.
- Before accepting a new rule, name what the rule invalidates. A rule with no listed casualties has not been checked.
- When writing a guard, a lint, or a CI check, enumerate the forms the fact takes rather than the form in front of you. A pattern matched against one example is an example, not a pattern.
- Sweep the whole tree, not the file being edited: `docs/`, `docs/decisions/`, `SPEC.md`, `README.md`, `AGENTS.md`, `examples/**`, tests, fixtures, and diagnostic snapshots. For editor-visible language changes, coordinate the corresponding work in `dorialang/doria-language-server`.
- Fix what is in scope, report what is not, and never leave a falsified claim standing because it was outside the diff.

### Language-server sweep (every stage or slice that changes user-visible language)

The blast radius does not stop at this repository's edge. The explicitly selected `dorialang/doria-language-server` checkout restates language facts and must be swept in the same beat, then reported as a distinct section. The sweep is:

- **Bump the `doriac` pin** in `doria-language-server/Cargo.toml` (`rev = "…"`) to the compiler commit this work lands, and confirm the workspace still builds. A pin left on an older revision is drift by definition.
- **Grep the hover/description tables** (`server/src/lib.rs`) for every fact the change touches, plus any claim that is now false regardless of whether this change caused it. Phrases scoped to a superseded stage — "this compiler currently supports…", "represents the EOF result of…", "alias" for a now-implemented type — are the signature of drift.
- **Add hovers for newly landed surface.** A type, intrinsic, or member that ships with no hover is a silent gap; enumerate what the stage added and cover it.
- **Check no-false-diagnostics coverage** for newly accepted syntax: forms the parser accepts must not surface as editor errors, and stage-named unsupported diagnostics must read as pending, never as invalid code.
- **Sweep syntax highlighting and shared editor fixtures** for the new keywords, types, and intrinsics.

Report the language-server work under its own heading, listing the pin revision, every string corrected, and every hover added. "No language-server impact" is a valid answer only when stated explicitly and checked.

### Installed tooling refresh (every delivered work unit)

A delivered stage, slice, or beat is not complete while developer-facing binaries still represent the previous compiler. Run this during active development and again after the compiler and coordinated language-server changes are committed:

```bash
php scripts/refresh_development_toolchain.php \
    --language-server /absolute/path/to/doria-language-server
```

The refresh installs compiled `doriac` and `doria-lsp` artifacts into Cargo's platform-neutral install root, verifies that both embed the same compiler revision, and rejects `PATH` entries that shadow them. A clean compiler checkout uses its exact Git commit. An active dirty checkout uses a deterministic `dev-<sha256>` identity over the current tracked and untracked source tree, so editor semantics and every compiler-revision-keyed Baton, processor, and language-server cache change whenever the source being tested changes; it never masquerades as the clean `HEAD` commit. The language-server checkout may also be dirty and is rebuilt from its current source. Release artifacts remain clean-commit builds. Its installation build target lives under the managed validation target (or `DORIA_VALIDATION_TARGET_DIR`), but it is a reclaimable build cache rather than an installed component: the refresh deletes that target before verification, then requires the installed compiler to compile and execute a native smoke program. Standalone `doriac` embeds both deterministic `doria-rt` profiles and materializes the selected verified archive outside Cargo's target tree; an installed compiler must never retain an absolute dependency on `target/`. Editor clients and Baton must consume these installed artifacts (or explicit/bundled release artifacts), never an implicitly discovered workspace `target/debug` executable.

`bin/doriac` remains an explicit from-source compiler-development launcher. It uses an isolated Cargo target directory and must never be linked, copied, or renamed into a machine-global `doriac`. On Windows, stop a running language-server process before refreshing if the OS prevents replacement of the installed executable; a failed replacement is a failed refresh, not permission to keep using the stale binary.

Locally-correct fixes are this project's dominant defect source. Every recorded instance was caught late — by review or by acceptance testing — at the most expensive moment available.

## Verifying claims

- Do not repeat another agent's assertion as fact. Cite it as a claim and verify it, or mark it unverified.
- Do not reason about the repository from a document that describes the repository. Read the tree.
- Early records are snapshots, not law. A record that says "writable locals" may say so because locals were all that existed when it was written, not because anything else is prohibited. Before citing an old record as a constraint, ask whether it decided something or merely described what existed at the time.
- Record numbers listed in the end-to-end plan's decision-record section are subject labels, not assignments. Assign real numbers at authoring time from the next free slot in `docs/decisions/`, and verify the slot is unused.
- Prose cites a record subject ("the Console/terminal decision") until `docs/decisions/NNNN-*.md` exists, and a number only afterwards. `scripts/check_docs_authority.php` enforces this.
- Console has an accepted direction record (0006) that predates the end-to-end plan; read it before designing Console, and later work elaborates it without silently contradicting it. DDO's early record (0007) is **superseded** by the plan's §9 DDO charter — treat §9 as authoritative and do not build on 0007.

## Language identity — permanent nevers

These are identity, not scope deferral. They do not become available later, and they are distinct from the "not yet" list in the end-to-end plan.

- Tracing garbage collection, and pervasive reference counting as the default memory model.
- Rust-spelled borrow sigils and lifetime annotations. Inference and elision only.
- Doria does not use `public`, `protected`, or `private` as member visibility modifiers. Members are externally accessible by default; `internal` is the only access-surface keyword.
- A broad PHP-style `array` type. Sequences are `T[]` typed arrays and named collections.
- `Vec` as a collection alias.
- PHP loose comparison, `===`, and `!==`.
- `instanceof`. `is` is the single type-test and narrowing operator; the fixit is `is`.
- Late static binding through `static::`. `static` is the member modifier; `self::` is the qualifier.
- Sigil-carrying static access (`Foo::$prop`). The fixit is `Foo::prop`.
- `print`. `echo` is the one output spelling.
- `__toString`. Display conversion is the `Displayable` contract.
- Catchable panics. Panic is fatal, non-catchable, and non-unwinding.
- Full dynamic reflection: instantiate-by-string, invoke-by-string, and field access by name. Compile-time introspection through attribute-driven codegen is the sanctioned mechanism for shape-driven behavior such as row mappers, serializers, dependency injection, and validation. Dynamic reflection fights the headless class representation, punches holes in the type system, defeats dead-code elimination, and is a deserialization-attack surface.
- `require`, `require_once`, and `include_once`. Doria `include` already means required include-once.
- C/C++ textual macro substitution, `#define`, and `#undef`.
- Raw escape sequences as any public standard-library surface. The terminal layer is capability-based.

## Working rules

- Treat `docs/doria-end-to-end-plan.md` as the master execution plan for future work. It answers future-work forks unless Andrew later amends it.
- Keep current sequencing in that plan and the internal pipeline notes.
  Completed decision records and feature guards retain their own delivered
  contracts, not a copied claim about which unrelated stage or slice is next.
  Link to the master plan for continuation instead of making every subsequent
  delivery rewrite historical records and unrelated guards.
- Treat supporting specification, notes, and decision files as subordinate where they conflict with the end-to-end plan.
- Treat `docs/doria-end-to-end-plan.md`, `docs/decisions/`, `SPEC.md`, `README.md`, `AGENTS.md`, and `docs/information-architecture.md` according to the documentation authority model. Supporting design notes are subordinate to the end-to-end plan and accepted decisions.
- Doria has a real ownership/borrow checker model in Doria spelling: readonly is shared borrow, writable is exclusive borrow, and `take` transfers ownership.
- Stage 25a's readonly and writable shared-ownership families are permanently disjoint. Keep their control blocks and ABI release operations distinct; access-object destruction releases its access registration before its strong ownership claim, including values stored in properties and collections. Shared-access conflicts retain P1501 as one catalogue family while carrying one of Decision 0106's three exact conditions in the typed `conflictReason` runtime fact; backends must not collapse or restate those reasons independently.
- `use` is namespace import/alias, `uses` is trait composition, and `with` is closure capture. These three keywords are not interchangeable.
- Keep compiler work incremental and tested, but never use incremental delivery as an excuse to make unsound language decisions.
- Do not make PHP the public identity of Doria. PHP is development context, migration context, and one optional compatibility backend; Doria should be described as its own native-first language.
- Do not describe Doria as a Rust language. Rust is only the bootstrap implementation language for the current `doriac`.

### Architecture

- Preserve the public compiler pipeline: lexer -> parser -> AST -> semantic/type checking -> Doria IR -> backend.
- Treat Doria IR as the checked compiler-owned representation. MIR is the single active native-oriented IR for control flow and runtime calls; later native work must extend or deliberately evolve it rather than add a parallel lowering path.
- The debug interpreter, Cranelift fast profile, and LLVM release profile consume the same validated typed MIR. Do not recreate a parallel native IR, bypass shared MIR validation, or execute user code as a native-compilation preflight.
- The durable parity manifest at `crates/doriac/tests/fixtures/native_parity_examples.txt` drives exact stdin/stdout/stderr/status and file-side-effect differential tests, and must cover every finite `examples/native/*.doria` fixture.
- `doria-rt` owns native entry, class allocation and free, raw device I/O, line discipline, file I/O, exact output, canonical display conversion, refcounted strings, and abort-only panic behavior. Its ABI is internal and never treated as stable.
- Do not let PHP backend needs leak into the parser, AST, semantic model, Doria IR, or native-oriented IR design.
- For native work, keep the fast Cranelift profile and optimized LLVM profile semantically equivalent for supported code. Differences may be in compile time, optimization, debug information, and binary quality, not Doria behavior.
- `--release` must select LLVM explicitly and may never silently fall back to Cranelift. Compiler builds without the optional LLVM feature must fail clearly.
- Native backends must call shared MIR validation. LLVM lowering must not use fast-math flags or unchecked undefined/poison-producing operations for defined Doria behavior.
- Do not let Cranelift or LLVM semantics decide Doria semantics. Backend-specific assumptions must remain behind Doria IR or native-oriented IR lowering.
- Class instances have a headerless, data-only payload with static per-type drop glue. Allocation normally uses the heap; proven nonescaping instances may use stack storage without changing layout, ownership, or destruction. Interface dispatch uses fat pointers rather than per-object headers.
- The object-representation machinery must not assume every aggregate with methods is a heap-allocated move type. Compiler-known inline Copy aggregates exist and share layout machinery with, but not the heap/move classification of, classes.

### Two clocks

- The parser tracks the accepted language; the checker tracks what is implemented. Accepted-but-unimplemented syntax must parse cleanly and then produce a semantic unsupported-feature diagnostic naming its landing stage, never a parser malformed-syntax error. The LSP delegates to the compiler and the website playground runs examples against it, so a parser that rejects future syntax makes valid Doria show as errors and destroys early developer-experience feedback.
- Grammar work is assigned, never implied. When syntax is accepted, its lexer/parser work goes at that moment into a named grammar slice or the nearest preceding stage. It is never left to the semantic stage that gives the syntax meaning, because that is the deferral this rule rejects.
- Every stage that activates syntax ships a compiler-side accepted-syntax regression test asserting that accepted-but-unimplemented forms yield stage-named unsupported diagnostics and zero parser errors. Coordinate the corresponding LSP no-false-diagnostics coverage in `dorialang/doria-language-server`.
- Do not confuse unsupported native backend coverage with invalid Doria. If a construct is valid Doria but unsupported by the current native slice, call it unsupported native backend coverage.

### Surface and spelling

- Treat PHP-shaped spellings such as `function`, `class`, `interface`, `trait`, `extends`, `implements`, `namespace`, `use`, `as`, `include`, `declare`, `echo`, `return`, `if`, `else if`, `else`, `while`, `for`, `foreach`, `try`, `catch`, `throw`, `new`, `->`, `::`, `.`, and `#[...]` as the default surface direction unless contradicted by an accepted decision.
- Apply "PHP's spelling is an artifact, not a decision" before importing PHP syntax. Ask whether PHP's spelling solves a problem Doria has. `read_line`, `is`, and sigil-free static access are deliberate Doria spellings, not compatibility gaps: each replaced a PHP spelling that existed only because of PHP's dynamic parser or its lack of enforced casing.
- Do not inherit PHP runtime semantics: loose typing, truthiness, dynamic properties, variable variables, `eval`, runtime include behavior, PHP autoloading, PHP arrays as every collection model, PHP references as-is, PHP trait conflict rules, and PHP magic behavior all require deliberate Doria decisions.
- Do not treat accepted PHP-shaped OOP syntax as permission to import all PHP runtime behavior.
- Do not make PHP output the semantic oracle for Doria OOP behavior.
- Preserve Doria's naming charter by category: built-in free functions use `snake_case`; userland free functions, methods, static methods, companion/type APIs, properties, parameters, and named arguments use `camelCase`. Classes, interfaces, traits, enums, and enum cases use `PascalCase`; constants use `SCREAMING_SNAKE_CASE`; type parameters use single Pascal capitals such as `T`, `K`, and `V`. Namespace segments are `PascalCase` with acronyms folded (`Doria\Std\Io`, `Doria\Std\Http` — never `IO` or `HTTP`). Keep the inherited magic-method spellings `__construct` and `__destruct`.
- Built-in free-function names are fully worded and never fused: `read_line`, not `readline`. Whitelisted abbreviations are only those more recognizable than their expansions, plus industry-universal single lexemes such as `printf` and `errno`. Whitelisting is always explicit and documented in the plan's naming charter.
- Keep type-coupled vocabulary on the type companion. For strings, `$string->` is limited to intrinsic data, measurements, and views, while every string-specific operation is a camelCase `String::` companion member. Doria has no public `str_*` family or string-operation instance-method aliases.
- String text operations use one shared Unicode implementation across the MIR interpreter and `doria-rt`: `length`, search indices, replacement, splitting, slicing, and padding operate on extended grapheme-cluster boundaries; `byteLength` alone reports UTF-8 bytes. Backends lower validated String intrinsics to the runtime ABI and never substitute host-locale or platform string behavior.
- Keep PHP-to-Doria spelling suggestions in shared compiler data so the future `doriac migrate php` command reuses one table rather than maintaining a second.
- Prefer nouns as properties and verbs as methods in Doria APIs and examples. Use property hooks for computed, validated, lazy, or guarded values instead of vague zero-argument noun methods such as `body()`.

### Types and values

- Preserve the accepted fixed-width numeric direction: `int` means `int64`, `float` means `float64`, and the accepted explicit numeric spellings are `int8`/`int16`/`int32`/`int64`, `uint8`/`uint16`/`uint32`/`uint64`, and `float32`/`float64`.
- No implicit conversions anywhere, including int-to-float. Conversion is explicit through companion intrinsics.
- Floating-point semantics are deterministic by default: IEEE 754, defined NaN and infinity behavior, and no fast-math-style transformations applied implicitly.
- Do not treat `array` as a Doria type. Doria has C-style typed arrays spelled `T[]`, such as `int[] $numbers`; broader collection APIs use `List<T>`, `Dictionary<K, V>`, `SortedDictionary<K, V>`, `Set<T>`, `SortedSet<T>`, `PriorityQueue<T>`, and `Deque<T>`. `Deque<T>` covers queue and stack use cases; `Queue<T>` and `Stack<T>` are not Doria type names. `array $items` and `List<array>` are invalid Doria surface syntax. PHP backend output may still use PHP `array` internally when lowering Doria collections.
- `mixed` is the only dynamic type and is unknown-flavored, never any-flavored: every value may flow in implicitly, and nothing may be done with it until narrowed. It is a boxed move type even when the payload is Copy.
- `object` does not exist. `null` is a literal, not a type-position name; nullable values are spelled `?T`. `void` is return-position only.
- Preserve the accepted typed equality and boolean operator direction: `==` and `!=` are typed equality/inequality; Doria does not use PHP loose comparison.
- Treat `not` as an exact synonym for `!`, `and` as an exact synonym for `&&`, and `or` as an exact synonym for `||`. Do not import PHP `and` / `or` precedence.
- Treat `xor` as a bool-only, non-short-circuiting boolean exclusive OR. It is not bitwise XOR.
- Treat `&`, `|`, `^`, and `~` as integer bitwise operators. Do not make `&` or `|` boolean aliases, and do not add `^^`.
- Do not add `nand`, `nor`, `implies`, `iff`, or `unless` without a new accepted decision.
- Treat `string` as immutable UTF-8 and Copy at the source level, backed by a private refcounted runtime representation. `echo` adds no newline and uses the same canonical display conversion as `.` and interpolation; never lower through newline-adding helpers such as `puts`.
- Doria is strongly typed in every parameter position. Free functions, methods, constructors, anonymous functions, arrow functions, interface requirements, trait requirements, property hook setters, callbacks, and future function-like forms must show explicit parameter types in docs, examples, tests, fixtures, and implementation grammar. Do not infer omitted parameter types and do not publish untyped arrow-function or anonymous-function parameters.
- Preserve readonly-by-default as the language default. Use class-level ergonomics such as `writable class` / `readonly class` before adding shorter aliases for `writable`.
- Keep closure execution backend-independent. Native closure descriptors are static and lean, use the two-word descriptor/environment carrier, allocate no environment for no-capture closures, use stack storage for proven nonescaping environments, and use one heap allocation for escaping environments. PHP consumes semantic and validated MIR closure plans through explicit compiler-generated carriers, environments, and `BindingId`-backed stable places; PHP automatic capture, `use (...)`, host callable semantics, and PHP references never define Doria behavior. Acquire captures in source order and release remaining owned captures in reverse logical order. Ordinary closures do not use reference counting.

### Classes and members

- Keep `writable` and `internal` separate: `writable` controls mutation, while `internal` controls API surface.
- Static identity law: declarations carry `$`, while class and static access is sigil-free (`Foo::prop`, `Foo::method()`, `self::prop`, `self::method()`).
- Treat `self` as reserved compiler vocabulary denoting the declaring class, in scope and type positions. `parent::member()` is the parent-implementation spelling; its full semantics land with inheritance.
- Enforce one member namespace per class across constants, static/instance properties, and static/instance methods. Do not use punctuation or call syntax to select among conflicting declarations.
- A constructor write to a writable static is ordinary mutation, not constructor init access. Constructor init access governs `$this` and the instance under construction only.
- Direct constructor `$this` is a construction root, not a writable receiver. It may initialize a direct uninitialized property and may traverse a definitely initialized writable property into ordinary writable child access. Every intermediate must be initialized, non-null, and writable; nested readonly properties receive no constructor-only initialization privilege.
- Independently owned values may initialize owning instance properties and replace initialized writable owning properties. Replacement acquires the new value before destroying the old one. Moving a value out of a property remains a separate object-invariant problem; do not combine move-in and move-out as one unsupported surface.
- A readonly static with a const-evaluable initializer is itself const-evaluable and may seed another static. Static initialization ordering resolves through the constant-evaluation dependency graph; cycles are rejected with the chain shown.
- Decision 0134 owns interfaces, traits, core value contracts, and public
  iteration. Conformance is nominal and declaration-site only; concrete objects
  remain headerless; erased interface values are two words; generic constraints
  dispatch statically; traits flatten before MIR. Decision 0135 extends user
  interfaces with distinct getter and setter contracts. `Error` retains its narrow
  compiler-known readonly stored `string $message` exception. Do not infer
  structural conformance, box primitives, add runtime trait objects, or let a
  backend reconstruct conformance or flattening.
  Decision 0139 extends explicit nominal conformance and class/trait methods
  and computed properties with local positive `where (...)` conditions. Stored
  state and lifecycle declarations remain unconditional. Preserve authored
  predicates and canonical member identities; only shared checked capability
  proofs may establish availability or a conformance witness.
- `Displayable` requires explicit `implements Displayable` and exactly
  `function toString(): string`. It is one of Decision 0134's compiler-known
  nominal core contracts, not structural conformance or implicit string
  conversion.
- Lifecycle methods are compiler-invoked protocol points, not ordinary methods. Their legal shapes are an allowlist; unspecified modifier combinations on magic names are rejected by default, and they are never callable directly.
- Everything dies in reverse of construction: owned locals and temporaries drop in reverse initialization order among values still owned, and a class's `__destruct` body runs before its properties drop in reverse declaration order. This deliberately matches C++ rather than Rust, so the language is uniform.

### Control flow and errors

- Treat basic `if` / `else if` / `else`, `while`, base `do ... while`, traditional `for`, integer range `foreach`, standalone `++` / `--`, and unlabeled `break;` / `continue;` as executable control flow. `if` is statement control flow and does not return a value; `when` is the executable value-returning conditional expression. `given` may prepare and gate `if`, `when`, or `while`; its setup runs once, while predicates on `given ... while` reevaluate before every condition check. Control-flow `finally` executes on `if`, `when`, `while`, and `do ... while` through shared backend-neutral finalizer regions. Normal completion and crossed structured exits run each finalizer exactly once, nested regions run inner-to-outer, same-loop `continue` skips that loop's finalizer, and fatal panic runs no finalizer. `for` is the explicit counter/index loop; `foreach` is preferred for collections and ranges. `0..10` is inclusive, `0..<10` is exclusive-end, and range `foreach` bindings are readonly per iteration. `break` exits the nearest enclosing loop, and `continue` jumps to the next nearest-loop iteration.
- Every `foreach` binding must carry an explicit type; `writable` is an access modifier, not a substitute for one. In two-binding `foreach`, treat the first source binding as syntax-neutral until semantics classifies it. `List<T>` and `T[]` provide a readonly zero-based canonical-`int` sequence index; Dictionary families provide their actual readonly key. Ranges, sets, deques, and Dictionary projections remain value-only. Compiler inference may power a missing-type diagnostic and fix, but it never accepts omitted binding types. Do not infer this matrix again in HIR, MIR, a backend, or tooling.
- A bare `{ ... }` block is a statement-level lexical scope and explicit cleanup boundary. It produces no value, needs no semicolon, and participates in fallthrough/return/break/continue cleanup. Do not introduce a `scope` keyword for this; `scope` remains reserved for concurrency vocabulary.
- Read-modify-write works on any writable place, not only locals: `$this->value++`, `$counter->value += 2`, `self::next += self::STEP`, and indexed places once collections land. Each desugars to a read-modify-write over the place-borrow rule, so a writable place is required and the ordinary one-writer rule applies. Value-producing `++` / `--` expression semantics remain future work; statement position only.
- Do not treat the native `0..125` process-exit range as the range of Doria integer values.
- Do not require `main` to return `int`. `main(): void` is valid; falling through or using bare `return;` means successful process status `0`.
- Do not allow `return <expr>;` in `main(): void`; it is a void-return semantic error.
- Treat panic as fatal, non-catchable, and non-unwinding. Explicit `panic("message")`, checked-integer failures, invalid float-to-int conversion, and an invalid `main(): int` process status use the abort-only status-101 path.
- An abort-only panic runs no cleanup. RAII guards therefore do not restore state on the panic path; say so honestly wherever a guard's guarantee is described, rather than implying panics are covered.
- Decision 0119 owns checked errors. `Error` is a compiler-known Move interface
  requiring explicit `implements Error` and an external readonly stored
  `string $message`; promoted readonly `message` satisfies it. `throw` is a
  statement that transfers owned Error values, `throws` follows an explicit
  callable return type, concrete catches cover the named class and descendants
  (Decision 0130), `catch (Error)` is the
  catch-all, and callers catch or declare every effect. Catch bindings are
  optional, and checked cleanup does not roll back side effects. A failed
  construction phase runs no destructor for that incomplete class; initialized
  fields and completed ancestor phases clean in reverse construction order.
  Stage 29 Slice 1 checking and AST/HIR
  are complete; keep descriptors, carrier/ABI, executable MIR, propagation,
  backend transport, I/O migration, and R1000 in their bound Slices 2 and 3.
  Never use panic, `Result<T, E>`, host exceptions, or a second cleanup model as
  an implementation shortcut.
- Errors escaping `main` are an orderly declared failure: destructors run on the propagation path and the process exits 70, distinct from a panic's 101. The split is machine-readable triage for a supervisor or host.

### Standard library and I/O

- The stdin spelling is `read_line`, never `readline`. The PHP spelling may appear only as migration input or in a fixit test that directs users to `read_line`.
- Treat `read_file` and `write_file` as UTF-8 text-file functions. `read_file` must validate before constructing a `string`; invalid bytes never enter a Doria string. `null` from `read_line` means EOF, never failure.
- File I/O is a three-tier family: UTF-8 text free functions, a binary `Bytes` tier, and a streaming `File`/stream-object tier. The free functions retain their current panic behavior until Stage 29 Slice 3 migrates failures to the exact canonical `Doria\Std\Io` Error identities. Slice 1 semantic availability alone does not change runtime I/O signatures.
- Compiler-known intrinsics are language, not library: `read_line`, `sprintf`, `printf`, `write_stderr`, `read_file`, `write_file`, `panic`, and the byte-I/O family are recognized before name resolution. They have no namespace, no prelude entry, and cannot be redeclared. Their names are reserved globally and permanently.
- Format strings for `sprintf` / `printf` must be literal and are checked at compile time. Keep the literal-format analysis structured for reuse; it has more than one planned consumer.
- Root the standard library at the reserved `Doria\Std` namespace (`Doria\Std\Term`, `Doria\Std\Math`, `Doria\Std\Io`, `Doria\Std\Json`, `Doria\Std\Net`, `Doria\Std\Data`). First-party modules that are not standard library sit at `Doria\<Module>`. Never use Rust-shaped `std::term` spellings; `scripts/check_docs_authority.php` guards this.
- The standard library is batteries-included: the default answer to "where is the X library?" is "in std", added deliberately over time. This never means everything ships at once.
- Double-quoted interpolation uses the ordinary Doria expression grammar. Literal `{` uses `\{`; bare `}` is literal, `\}` is accepted, and brace doubling is rejected. Preserve left-to-right exactly-once evaluation and one canonical display conversion for interpolation, `.`, `echo`, and `%s`.
- Interpolation, string-anchored concatenation, and `%s` materialize an ordinary reusable `string`; they do not authorize direct scalar-to-string assignment, argument coercion, primitive `toString`, `String::from` aliases, or casts.

### Namespaces and resolution

- Preserve the accepted namespace/import/include/directive direction: namespaces are semantic symbol ownership, `use` is semantic import and name aliasing, `include` is required include-once compile-time source inclusion, and `declare` is a structured compiler/source directive.
- Any name containing `\` is absolute; unqualified names resolve through context. Doria has no leading-`\` form. This deliberately diverges from PHP, where a qualified-but-not-leading-`\` name is relative to the current namespace and the same spelling can mean two things depending on a distant `use` line.
- Use one resolution chain for every symbol kind: imports, then current namespace, then prelude. No per-kind special cases; PHP's global fallback for functions but not classes is a wart, not a model.
- Accept group imports (`use Doria\Std\Math\{Vector2, Vector3};`) and aliasing (`use X as Y;`). Reject wildcard imports: they reintroduce resolution-at-a-distance and make adding a library symbol a breaking change for every importer.
- The prelude is a small documented list the compiler injects, not a glob. Userland may shadow prelude names; compiler-known names may never be shadowed. Prelude additions ride the edition mechanism.
- Do not describe `include` as PHP runtime include, and do not treat `include` as the normal import mechanism.
- Do not confuse `use` with `include`, and do not confuse `use` with Baton package resolution.
- Use `use` only for namespace/file-scope semantic imports and aliases; use `uses` for class-body or trait-body trait composition.
- Do not document or implement class-body `use TraitName;` as accepted Doria; PHP migration should rewrite it to `uses TraitName;`.
- Do not implement `goto` without a separate accepted decision.
- Do not confuse source/compiler directives with runtime control flow.

### Tooling and ecosystem

- Language-server transport, syntax highlighting, shared editor fixtures, and IDE clients live in `dorialang/doria-language-server`; do not add them back to this compiler repository.
- Keep compiler frontend services reusable by `doria-language-server`, and coordinate protocol/editor updates when language behavior changes.
- Treat TextMate/editor highlighting as editor UX only, not lexer, parser, compiler, or LSP semantic-token support.
- Use `doria` fences for Doria Markdown examples. Keep `php` fences only for generated PHP, PHP interop, or PHP migration input/output.
- Planned Doria keywords may be highlighted in editor tooling to keep docs readable, but highlighting must never be described as compiler implementation.
- Do not mark rejected Doria syntax as accepted language syntax in editor tooling.
- Keep self-hosting in mind when designing compiler APIs, diagnostics, source management, Doria IR, and the standard library.
- Keep native desktop, game engine, C-library binding, and raylib goals visible when designing Doria IR, future native-oriented IR, runtime, memory representation, FFI, and performance benchmarks.
- Performance cases, manifests, raw samples, and report schemas live in the separate `dorialang/benchmarks` repository. `benchmarks-revision.json` pins the coordinated revision; do not add a second runner here or silently substitute a different compiler/build driver. A future `baton bench` orchestrates that same engine.
- Every revision this repository pins into another repository is declared in `cross-repo-pins.json` and verified by `scripts/check_cross_repo_pins.php`, which proves the revision is reachable from a published ref rather than merely present in a local checkout. Declare a new pin there; do not write another bespoke checker. Never restate a revision in the manifest — the manifest says where the revision lives and how to read it, so there is exactly one copy. `scripts/check_benchmark_revision.php` validates the pinned sibling *checkout* and is not a substitute: a sibling on unpushed work satisfies it while the pin names a commit nobody else can fetch. Sibling repositories carry their own `cross-repo-pins.json` and are verified with `--siblings`. Private repositories require an explicit read-only credential: CI uses `DORIA_CROSS_REPO_TOKEN` when configured and requires remote verification in that case; without it, reachability is reported as `UNVERIFIED`, never as passed. Publishing or coordinated release work must run `--require-remote` with suitable credentials.
- Compiler performance-report structure is opt-in and derived from existing AST, semantic, HIR, MIR, validation, code-generation, runtime-selection, and link work. Do not add an extra counting pass or make ordinary compilation allocate report state. Missing resource/profiler metrics are unavailable, never zero.
- Performance evidence checks committed stdout, stderr, and status before timing, keeps Cranelift and LLVM distinct, and records exact compiler/repository/build provenance. Shared CI may enforce deterministic structure, but noisy wall-clock thresholds require a controlled runner.
- Keep Baton architecturally outside the compiler pipeline. Baton may orchestrate projects and invoke `doriac`; it must not duplicate parsing, semantic analysis, type checking, Doria IR lowering, or code generation.
- CLI commands wrap reusable compiler services rather than owning compiler behavior, so future REPL, notebook, and incremental tooling never needs a second frontend.
- Keep executable initializers and attribute expressions represented as Doria concepts, not PHP workarounds.
- Keep PHP-to-Doria migration architecturally separate from the Doria parser. The migration tool may parse PHP, but Doria itself should parse Doria.
- Do not introduce external Rust crates unless they remove real complexity and the repository is ready to manage that dependency.
- Do not add repository utility scripts in Python, JavaScript, shell, or another scripting language out of habit. Prefer Rust for compiler/project tooling and PHP for small repository text/JSON/regex helpers unless a different tool has an explicit, documented advantage for that specific task.
- Tier-1 platforms are Linux, macOS, and Windows. Every runtime syscall-surface addition lands with its Windows implementation in the same change — never "Unix now, Windows later."

## Global planning and documentation hygiene

- The end-to-end plan is the skeleton.
- The compiler, language server, editor integrations, and website remain unreleased until the end-to-end plan is complete. Public READMEs and product-facing copy describe the completed language and toolchain; never expose interim stage completion, implementation drift, or "planned/not yet supported" caveats there. Keep those facts in the end-to-end plan, internal pipeline notes, tests, and agent guidance.
- Implementation prompts must start from the skeleton, not from local file edits.
- Before generating or executing a prompt, check whether an open PR already covers the work.
- Before adding docs, check `docs/information-architecture.md`.
- Do not create parallel roadmaps.
- Do not patch stale planning docs when deletion or redirection is the correct fix.
- Do not list deleted or superseded docs in "Read first."
- If a file duplicates the end-to-end plan, stop and classify it.
- A clear picture is required before implementation; a complete picture is not required.
- Local MVP work must not undermine the long-term architecture.
- When a design decision affects parser, AST, HIR, MIR, backend, LSP, editor grammar, docs, and tests, plan the full surface area up front, even if implementation is sliced; LSP and editor work is coordinated in `dorialang/doria-language-server`.
- The end-to-end plan states decisions; decision records hold rationale, alternatives, and consequences. Do not put the same reasoning in both. A plan entry that grows into an essay is a signal the record needs authoring, not that the entry needs expanding.
- Documentation and examples may only demonstrate behavior the plan or an accepted decision record specifies. Specified-but-unimplemented features shown in docs carry the stage in which they land.

Prompt checklist before implementation:

- What stage or decision in the end-to-end plan does this belong to?
- Is there an open PR already doing this?
- Which source-of-truth docs own this topic?
- Which files are active vs historical?
- Is this a local patch or a skeleton-aligned change?
- What future speed bumps will this remove?
- What future work must this avoid duplicating?
- What does this change invalidate elsewhere?

## Documentation conventions

- Markdown tables are whitespace-padded so every pipe aligns: cells pad to the column's maximum width, and separator dashes fill that width plus two. Editing one cell means re-padding the whole table.
- Match the surrounding section before writing into it. Measure the length and structure of the units already there; a bullet five times the length of its neighbours is wrong even when every word is true.
- In the end-to-end plan's stage list, a stage with slices, corrective beats, or other named subsections uses one parent-stage bullet followed by one indented bullet per subsection. Do not compress several subsections into one wall-of-text paragraph.
- The end-to-end plan's decision-record list holds one short clause per subject, separated by ` · `, with no bold and no trailing period before the separator.
- Use American spelling: behavior, labeled, favor.
- Project spellings: Fibonacci, Mojibake, Multithreaded.

## MVP non-goals

Scope and schedule live in the end-to-end plan's out-of-scope section, not here. That list is "not yet"; the permanent nevers above are "not ever". Do not restate either list in this document — check the plan.

Small native backend smoke tests are not ruled out by any non-goal. They are preferred once the required semantics are explicit enough to avoid backend-shaped shortcuts.

## Verification

Run core checks for compiler changes:

```bash
php scripts/validate_work_unit.php
```

This runner performs formatting, workspace-wide Clippy and tests, production compiler/runtime builds, and the direct compiler/native smokes without first compiling every test target redundantly in the dev profile. When the work changes LLVM behavior, run `php scripts/validate_work_unit.php --llvm`; this reuses a fixed, separately hashed LLVM cache instead of mixing feature graphs in the ordinary target.

Run documentation guardrails for documentation changes:

```bash
php scripts/check_docs_authority.php
```

`php scripts/run_guards.php` runs every `check_*.php` and `test_*.php` guard. CI and the validation runner both call it, so a new guard needs no registration. Guard behavior, not generator source text: a check that names a private function of a generator breaks when the generator changes and proves nothing about the output. PHP output is guarded by `php_native_comparison_tests`, which runs every program on disk under PHP and as a native executable and compares the two.

Run backend-specific checks only when the touched task depends on that backend. For the current PHP compatibility backend:

```bash
cargo run -p doriac -- compile examples/php/person.doria --target php --out build/person.php
```

When native backend work changes supported behavior, run linker-independent Cranelift and LLVM object tests plus the complete durable interpreter/Cranelift/LLVM differential suite across tier-1 platforms. The durable manifest must include every finite native example and compare exact stdout, stderr, status, and declared file side effects. Consult the internal pipeline notes and the end-to-end plan for the currently supported surface — do not infer it from this document. Normal interpretation has no artificial block or call-depth cap, and native compilation has no interpreter preflight. Only `main(): int` crosses the `0..125` process-status boundary. Run leak checks when runtime ownership paths change, and never describe an unexecuted check as passing.
