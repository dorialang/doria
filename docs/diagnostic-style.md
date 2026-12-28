# Doria diagnostic style

Constructor-role diagnostics preserve intent rather than suggesting a renamed
parameter. A compatible inherited-property collision offers a machine-applicable
`override` insertion and a reviewed `parameter` alternative; E0727 remains for
actual hiding. Role placement, order, duplicates, and conflicts receive causal
fixes that never invent parent forwarding or property assignments.

This guide is normative for compiler diagnostics and for every consumer of the
compiler's structured diagnostic model.

## Write for the person fixing the program

A diagnostic answers three questions in this order:

1. What went wrong?
2. Where did it happen, including the other location when two places conflict?
3. Why is it invalid and what can the programmer do next?

The title is a short, stable summary in Title Case. It is not a complete
sentence and has no trailing full stop. Put dynamic detail and reasoning in a
label or explanation, not in an ever-growing title.

Use Doria vocabulary. Say that a value was given away and is still being used;
say readonly, writable, owns, and ownership transfer. Do not teach users Rust
terms such as borrow checker, lifetime, move semantics, or mutable reference.
Stages, slices and decision records are planning vocabulary, not product
vocabulary, and no text the compiler shows or writes names one by number. A
help line names only operations the reader can use today. A temporarily unsupported accepted feature should say that it is not available
yet and may link to its landing documentation.

## Capitalization

All user-facing headings, prefixes, and titles use Title Case:

- `Error`, `Warning`, `Note`, `Help`, `Related`, and `Why`
- `Suggested Fix` and `Caused By`
- `Internal Compiler Error`
- runtime `Panic` and `Call Path`
- `Compilation Failed` and `Compilation Completed With Warnings`

Short source labels use Title Case (`Value Given Here`, `This Operation Needs
Writable Access`). Explanations, notes, and help use ordinary sentence-case
prose. Code, identifiers, and type spellings use backticks and retain their
exact case.

## Labels and source context

Give the actual failure a primary label. Add secondary labels for declarations,
earlier ownership transfers, previous access sites, conflicting types, and
causal locations. Every label carries its source identity; never encode a file
name or a byte range only in prose.

Every location names the source its span is in. Producers build labels, fix
edits, and runtime locations without knowing which sources a consumer will
present, so preparation gives them their identity: `prepare_diagnostics` for a
single presented source, `prepare_diagnostics_with_source_map` for a project.
No producer or consumer resolves locations on its own. A compiler-owned source
(`SourceId::is_compiler_owned`) cannot be opened by any reader, so preparation
removes a secondary label or fix in one, and a primary or runtime location in
one keeps its message without a position. Producers still report such a site
at the authored location that reached it. A location is never shown with
another source's text.

Prefer a small amount of relevant context. Rendering must remain correct for
UTF-8, combining/wide characters, tabs, empty lines, long lines, narrow
terminals, multi-line spans, and labels in another file. Byte offsets are the
compiler interchange coordinate; renderers and LSP adapters derive their own
display/UTF-16 positions from source text.

## Explanations, notes, and help

`Why` explains the language rule. `Note` adds relevant facts or provenance.
`Help` gives a next action. Do not repeat the title in all three. A diagnostic
may carry several notes and help items.

Unsupported-development diagnostics must distinguish valid-but-not-yet-covered
Doria from invalid language. Backend limitations explain that language checking
succeeded and that one output target could not preserve or emit the program.

Inheritance diagnostics name the violated source contract, not an internal
layout or dispatch mechanism. Point to both declarations when a closed parent,
member collision, or incompatible override is involved. Missing `override` and
redundant `open override` may offer exact modifier edits; signature, receiver,
return, default, generic, and checked-effect incompatibilities require review
unless the only safe edit is mechanically certain. Do not expose descriptor,
carrier, thunk, slot, or vtable vocabulary as the user's mistake. Decision 0134's
trait composition is implemented in Slice 4. Interface runtime, core value
operations, and public iteration are implemented; E0493/E0758/E0759 remain
reserved. A composed-member diagnostic retains the authored location and relates
it to the composing class/use. Missing override guidance asks for a class-authored
wrapper, never a forbidden trait modifier or a guessed automatic implementation.
Slice 5 is a closure checkpoint, not an unsupported-execution boundary.

## Suggested fixes

Every structured fix declares one applicability:

- `Machine Applicable`: exact edits are safe to apply without judgment.
- `Requires Review`: edits are plausible but may alter intent.
- `Informational`: an example or direction, not an automatic edit.

A fix may contain edits in several files. Editors and the website may expose an
automatic action only for `Machine Applicable`; the other classes remain visible
guidance.

## Output contracts

`--diagnostic-format human` and `concise` write to stderr. Human output provides
labels and explanations; concise output is one line per diagnostic. Compilation
findings end with a Title Case compilation summary. A runtime outcome instead
ends with `Process Exited With Status <status>`.

`--diagnostic-format json` writes one schema-version-1 envelope to stdout. It is
deterministic, structured, and contains no ANSI. Consumers must use fields, not
parse rendered prose. Schema changes that remove or reinterpret a field require
a version increment. A location whose source text is unavailable keeps its
`source` and byte `span` and has a `null` `range` (call-path frames: `null`
`line` and `column`).

Only an error stops a command. A program whose findings are warnings and
notes checks, compiles and runs, and every command exits as it would without
them. `check` reports its warnings as its result: on stderr with the
`Compilation Completed With Warnings` summary before `OK`, or in its JSON
envelope. Every other command writes its warnings to stderr in the selected
format, because stdout carries its own result: the output path, the program's
output, or the metadata, HIR or MIR document.

`--diagnostic-color auto` colors only an interactive stderr and honors
`NO_COLOR`. `always` and `never` are explicit and testable.

## Failures outside ordinary language checking

Backend and external-tool errors have a concise public title and explanation;
complete tool output is retained as developer details in JSON and is shown in
human output only when diagnostic debugging is requested.

An internal compiler error uses the dedicated `Internal Compiler Error`
envelope, includes toolchain version and build commit, and asks for a report.
Raw Rust panic messages and backtraces are not the default interface.

Runtime panic is separate from compilation but uses the same `Diagnostic`
model. Preserve its catalogue identity, precise source label, explanation
facts, `Call Path`, abort-without-cleanup behavior, and status 101 across all
backends. No consumer may parse human panic prose.

Call paths identify authored functions, methods, hooks, and closures. Private
direct-entry symbols and dispatch adapters are not additional authored calls.
Shared MIR records adapter frame ownership explicitly; transparent entries retain
the caller's source site. Closure names use their existing source identity, and
method names use their nominal declaring class and member, not generated symbols.

## Catalogue entries

Every diagnostic code has a documentation entry in
`crates/doria-diagnostic-catalogue/entries/<CODE>.md` (Decision 0145). An entry
is what `doriac explain <code>` prints and what the website shows at the
diagnostic's link. It documents the code as a whole; the message written where
the code is raised stays specific to the program.

- The title is Title Case with no closing period. Mark it `Title: fixed` when
  the compiler raises the code under exactly that title, and `Title: varies`
  when the compiler's title depends on the program.
- `## Explanation` says what the code means in one to three short paragraphs.
- `## Fix` names the concrete change, with real member and keyword names.
- `## Example` is one small program whose first error is this code and which
  contains no other mistake. For a runtime panic the program compiles and
  panics with the code when run. A code that no program raises on demand has
  a sentence in place of the program, beginning `No program raises this code
  on demand`.
- `Family:` names the entry's family from `entries/FAMILIES.txt`.
- A code for a feature the compiler does not have yet says so without reading
  as a rejection: `Availability: planned` when the feature is part of Doria
  for the first full release, `Availability: later` when Doria reserves it
  for a later one. A `later` entry states the reservation as the release's
  rule, without `today` or `as before`.
- A code that nothing raises any more is retired, not deleted: it moves to
  `RETIRED_DIAGNOSTIC_CODES` and its number is never reused.
- A new code arrives with its entry. A code never joins
  `entries/WITHOUT_ENTRY.txt`; it only leaves it.

The rules above for diagnostic prose apply to entries: plain Doria vocabulary,
no compiler internals, no development stages.

## Review checklist

- The code is catalogued and its default severity/kind are correct.
- The title and every heading are Title Case.
- The primary span identifies the actionable token.
- Related source locations are structured secondary labels.
- Consumers prepare diagnostics (with the source map for a project) and do not
  resolve label sources themselves.
- The explanation teaches one Doria rule in plain language.
- Help is actionable and does not suggest unavailable syntax.
- Fix applicability is honest and all edits carry source identities.
- Recovery does not emit exact duplicates or cascades without new information.
- Human, concise, JSON, LSP, and playground consumers preserve the same facts.
