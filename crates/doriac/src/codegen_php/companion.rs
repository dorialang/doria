//! PHP output as host of the native companion library (Decision 0148
//! sections 22 and 23, entry ABI version 1).
//!
//! A program with unsafe regions runs each region as one call into its
//! companion, `<stem>.native.<ext>` beside the generated PHP. The PHP
//! checks the companion's sidecar against the plan it was generated for,
//! loads the library with `FFI::cdef` after the shared runtime, and
//! attaches its host record before the first region runs. Each region call
//! keeps a frame of the region function's MIR locals: a local that lowers a
//! source binding takes that binding's PHP value before the call and gives
//! it back after, and the exit the region took continues as the source
//! statement at the unsafe site would.

use super::{emit_php_string_literal, hex_bytes};
use crate::backend::BackendError;
use crate::diagnostics::Diagnostic;
use crate::mir;
use crate::source::Span;

/// The companion plan of a program with unsafe regions.
#[derive(Debug)]
pub(super) struct Sites {
    program: mir::Program,
}

impl Sites {
    /// The plan of a program whose MIR has a companion; `None` without one.
    pub(super) fn build(program: &mir::Program) -> Result<Option<Self>, BackendError> {
        if program.companion.regions.is_empty() {
            return Ok(None);
        }
        let sites = Self {
            program: program.clone(),
        };
        sites.check_supported()?;
        Ok(Some(sites))
    }

    pub(super) fn program(&self) -> &mir::Program {
        &self.program
    }

    /// The values a companion of this program would pass that PHP output
    /// does not carry yet: foreign strings, and foreign structs and unions,
    /// crossing a region's edge, a host operation's or a C-callable
    /// function's.
    fn check_supported(&self) -> Result<(), BackendError> {
        let companion = &self.program.companion;
        let mut diagnostics = Vec::new();
        for (index, region) in companion.regions.iter().enumerate() {
            let (function, unsafe_region) = self.lowering(region);
            let operations = companion
                .host_operations
                .iter()
                .filter(|operation| operation.region == index)
                .flat_map(|operation| {
                    operation
                        .arguments
                        .slots
                        .iter()
                        .chain(&operation.results.slots)
                });
            let refused = region
                .inputs
                .slots
                .iter()
                .chain(&region.outputs.slots)
                .chain(operations)
                .find(|slot| {
                    !super::from_mir::host::carries(
                        slot.value,
                        function.locals[slot.value.local.0].ty,
                    )
                });
            if let Some(slot) = refused {
                diagnostics.push(crate::unsafe_code::companion_form(
                    unsafe_region.keyword,
                    "These Values Cannot Cross Into Unsafe Code In PHP Output Yet",
                    format!(
                        "`${}` crossing into unsafe code is part of Doria; PHP output does not pass foreign strings, or foreign structs and unions, to unsafe code yet",
                        function.locals[slot.value.local.0].name.trim_start_matches('$')
                    ),
                ));
            }
        }
        for callback in &companion.callbacks {
            let carried = callback
                .arguments
                .slots
                .iter()
                .chain(&callback.results.slots)
                .all(|slot| {
                    slot.value.kind == mir::UnsafeRegionValueKind::Native
                        && super::from_mir::host::carries(
                            slot.value,
                            callback.forwarder.locals[slot.value.local.0].ty,
                        )
                });
            if !carried {
                let span = self.program.functions[callback.function.0].source_span;
                diagnostics.push(crate::unsafe_code::companion_form(
                    span,
                    "C-Callable Functions Cannot Be Built For PHP Output Yet",
                    "a C-callable function that takes or returns foreign structs or unions is part of Doria; PHP output does not build it yet",
                ));
            }
        }
        if diagnostics.is_empty() {
            Ok(())
        } else {
            Err(BackendError::from_diagnostics(diagnostics))
        }
    }

    fn lowering(&self, region: &mir::CompanionRegion) -> (&mir::Function, &mir::UnsafeRegion) {
        let lowering = region.lowerings[0];
        let function = &self.program.functions[lowering.function.0];
        (function, &function.unsafe_regions[lowering.region])
    }
}

/// The companion's declarations for `FFI::cdef`: the host record and the
/// native frame and fact records its panic sink reads, then every region
/// entry. The records cross as `void *`, so the library's declarations
/// and the runtime's never need to name one type.
fn declarations(program: &mir::Program) -> String {
    let mut declarations = String::from(
        "typedef struct DrStackFrameV2 {\n    const struct DrStackFrameV2 *parent;\n    const uint8_t *function_name; size_t function_name_length;\n    const uint8_t *source_path; size_t source_path_length;\n    const uint8_t *source_text; size_t source_text_length;\n    size_t function_span_start; size_t function_span_end;\n    size_t active_span_start; size_t active_span_end;\n} DrStackFrameV2;\ntypedef struct DrRuntimeFactV2 {\n    const uint8_t *name; size_t name_length; size_t kind; uint64_t value; size_t value_length;\n} DrRuntimeFactV2;\ntypedef struct DrRegionHostV1 {\n    int32_t (*call)(void *host, uint32_t operation, void *arguments, void *results);\n    void (*panic)(void *host, const DrStackFrameV2 *frame, const uint8_t *code, size_t code_length,\n        const uint8_t *message, size_t message_length, const DrRuntimeFactV2 *facts, size_t fact_count);\n} DrRegionHostV1;\n",
    );
    let entries = program
        .companion
        .regions
        .iter()
        .map(mir::CompanionRegion::entry_symbol)
        .chain(
            program
                .companion
                .bindings
                .iter()
                .map(mir::CompanionBinding::entry_symbol),
        );
    for entry in entries {
        declarations.push_str(&format!(
            "int32_t {entry}(void *host, const void *caller_frame, void *inputs, void *outputs);\n"
        ));
    }
    declarations
}

/// Emits the companion's loader and host after the shared runtime's. The
/// host operations and the tables of slot records the host reads follow
/// the program's declarations (`from_mir::host`).
pub(super) fn emit_runtime(output: &mut String, sites: &Sites) -> Result<(), BackendError> {
    let source = &sites.program().source;
    output.push_str("$__doria_native_failures += [\n");
    for (key, explanation) in [
        ("companionMissing", "The native companion library or its sidecar is missing or unreadable."),
        ("companionIdentity", "The native companion library or its sidecar does not match this generated PHP program."),
        ("companionLoad", "PHP could not load the verified native companion library on this host. Its architecture and the native libraries it links must be present."),
    ] {
        let diagnostic = Diagnostic::new(
            "B3605",
            "PHP native companion library is unavailable",
            Span::default(),
        )
        .with_title("PHP Native Companion Library Is Unavailable")
        .with_explanation(explanation)
        .with_help("Deploy the generated PHP output together with the `.native` library, its `.native.json` sidecar and the `.doria-runtime` directory the compiler wrote beside it, on a matching platform.");
        output.push_str(&format!(
            "    {} => {},\n",
            emit_php_string_literal(key),
            emit_php_string_literal(&(diagnostic.render(source) + "\n"))
        ));
    }
    output.push_str("];\n");
    let expected = crate::native_companion::expected_sidecar_of(
        sites.program(),
        crate::backend::NativeProfile::Fast,
    )?;
    output.push_str(&format!(
        "$__doria_companion_expected = json_decode(hex2bin({}), true);\n",
        emit_php_string_literal(&hex_bytes(expected.to_string().as_bytes()))
    ));
    output.push_str(
        &RUNTIME
            .replace(
                "__DORIA_COMPANION_EXTENSION__",
                &emit_php_string_literal(crate::codegen_native::shared_library_extension()),
            )
            .replace(
                "__DORIA_COMPANION_DECLARATIONS__",
                &declarations(sites.program()),
            ),
    );
    Ok(())
}

const RUNTIME: &str = r#"
final class __DoriaCompanion
{
    private static ?FFI $library = null;
    private static ?FFI\CData $host = null;
    /**
     * The region and binding calls in progress, innermost last. Each keeps
     * its frame of the callable's locals by local number, its outputs
     * record and slots, the values operation 0 accepted, the native
     * memory it lent the companion, the host storage a region the
     * companion returns can lie in (`views`), and the native copies of
     * host arrays the companion reads and writes (`copies`).
     */
    private static array $calls = [];

    public static function get(): FFI
    {
        if (self::$library !== null) { return self::$library; }
        // The companion links the shared runtime, which loads first.
        $runtime = __DoriaNativeIo::get();
        global $__doria_companion_expected;
        $stem = pathinfo(__FILE__, PATHINFO_FILENAME);
        $name = $stem . ".native." . __DORIA_COMPANION_EXTENSION__;
        $path = __DIR__ . DIRECTORY_SEPARATOR . $name;
        $sidecar = __DIR__ . DIRECTORY_SEPARATOR . $stem . ".native.json";
        $document = @file_get_contents($sidecar);
        if ($document === false || !is_file($path) || !is_readable($path)) {
            __DoriaNativeIo::fail("companionMissing");
        }
        $metadata = json_decode($document, true);
        if (!is_array($metadata) || ($metadata["library"] ?? null) !== $name) {
            __DoriaNativeIo::fail("companionIdentity");
        }
        foreach ($__doria_companion_expected as $field => $expected) {
            if (!array_key_exists($field, $metadata) || $metadata[$field] !== $expected) {
                __DoriaNativeIo::fail("companionIdentity");
            }
        }
        if (@filesize($path) !== ($metadata["bytes"] ?? null) ||
            @hash_file("sha256", $path) !== ($metadata["sha256"] ?? null)) {
            __DoriaNativeIo::fail("companionIdentity");
        }
        try {
            $library = FFI::cdef(<<<'DORIA_COMPANION_ABI'
__DORIA_COMPANION_DECLARATIONS__DORIA_COMPANION_ABI, $path);
        } catch (Throwable) {
            __DoriaNativeIo::fail("companionLoad");
        }
        // The record lives for the process: the runtime keeps its address.
        $host = $library->new("DrRegionHostV1", false);
        $host->call = static function ($record, int $operation, $arguments, $results): int {
            return __DoriaCompanion::call($operation, $arguments, $results);
        };
        $host->panic = static function ($record, $frame, $code, int $codeLength, $message,
            int $messageLength, $facts, int $factCount): void {
            __DoriaCompanion::panic($frame, $code, $codeLength, $message, $messageLength, $facts, $factCount);
        };
        $runtime->dr_v1_attach_region_host(FFI::addr($host));
        self::$host = $host;
        return self::$library = $library;
    }

    /** Whether a region call is in progress, so nothing may leave through PHP. */
    public static function active(): bool
    {
        return self::$calls !== [];
    }

    /**
     * Runs region `$region` with `$frame`, which holds by reference each
     * local the region reads or writes from its surroundings, so the
     * outputs it gives back and every host operation write those locals.
     * Returns the frame with the exit taken at key -1 (-1 for fallthrough).
     */
    public static function run(int $region, array $frame): array
    {
        global $__doria_companion_regions;
        $library = self::get();
        [$symbol, $inputSize, $outputSize, $exitOffset, $inputs, $outputs] =
            $__doria_companion_regions[$region];
        $record = $library->new("uint8_t[" . max($inputSize, 1) . "]");
        $result = $library->new("uint8_t[" . max($outputSize, 1) . "]");
        $top = self::enter($library, $result, $outputs, $frame);
        self::storeAll($library, $top, $inputs, self::address($library, FFI::addr($record)), true);
        $caller = self::callerFrame($library, self::$calls[$top]["kept"]);
        // What the program wrote leaves before anything the region's
        // foreign code writes (Decision 0148, amendment of 2026-12-18).
        self::flush();
        $status = $library->$symbol(FFI::addr(self::$host), $caller, FFI::addr($record), FFI::addr($result));
        self::copyBack($library, self::$calls[$top]["copies"]);
        $base = self::address($library, FFI::addr($result));
        self::loadAll($library, $top, $outputs, $base, true);
        $frame = array_pop(self::$calls)["frame"];
        $frame[-1] = $status === 0
            ? -1
            : unpack("l", FFI::string(self::pointer($library, $base + $exitOffset), 4))[1];
        return $frame;
    }

    /**
     * Calls the extern declaration's function of binding `$index` with
     * `$values`, its arguments, through its binding entry in the companion
     * (Decision 0148 section 23), and returns its result.
     */
    public static function binding(int $index, array $values): mixed
    {
        global $__doria_companion_bindings;
        $library = self::get();
        if (!isset($__doria_companion_bindings[$index])) {
            self::end("binding " . $index . " passes values PHP output does not hold");
        }
        [$symbol, $parameters, $results, $inputSize, $outputSize] = $__doria_companion_bindings[$index];
        $frame = [];
        foreach ($parameters as $position => $slot) { $frame[$slot[0]] = $values[$position]; }
        $record = $library->new("uint8_t[" . max($inputSize, 1) . "]");
        $output = $library->new("uint8_t[" . max($outputSize, 1) . "]");
        // A callback the foreign function makes runs inside this call.
        $top = self::enter($library, $output, $results, $frame);
        self::storeAll($library, $top, $parameters, self::address($library, FFI::addr($record)), true);
        $caller = self::callerFrame($library, self::$calls[$top]["kept"]);
        self::flush();
        $library->$symbol(FFI::addr(self::$host), $caller, FFI::addr($record), FFI::addr($output));
        self::copyBack($library, self::$calls[$top]["copies"]);
        self::loadAll($library, $top, $results, self::address($library, FFI::addr($output)), false);
        $frame = array_pop(self::$calls)["frame"];
        return $results === [] ? null : $frame[$results[0][0]];
    }

    /**
     * `host->call`: operation 0 accepts an output the companion owns, a
     * callback's operation runs its C-callable function, and any other
     * runs that host operation of the innermost region. Control passes to
     * PHP and back around each, so the native copies of host arrays give
     * their writes to PHP first and take PHP's after, and what PHP wrote
     * leaves before the companion's foreign code runs again.
     */
    public static function call(int $operation, $arguments, $results): int
    {
        try {
            $library = self::$library;
            self::toHost($library);
            self::dispatch($library, $operation, $arguments, $results);
            self::toCompanion($library);
            self::flush();
            return 0;
        } catch (Throwable $failure) {
            self::end(get_class($failure) . ": " . $failure->getMessage());
        }
    }

    private static function dispatch(FFI $library, int $operation, $arguments, $results): void
    {
        global $__doria_companion_callbacks, $__doria_companion_host_operations,
            $__doria_companion_operations;
        $top = count(self::$calls) - 1;
        if ($operation === 0) {
            self::accept($library, $top, $arguments, $results);
            return;
        }
        if (isset($__doria_companion_callbacks[$operation])) {
            [$function, $parameters, $result] = $__doria_companion_callbacks[$operation];
            $values = [];
            foreach ($parameters as $slot) {
                $values[] = self::load($library, $top, $slot, self::address($library, $arguments) + $slot[1], false);
            }
            $value = $function(...$values);
            foreach ($result as $slot) {
                self::store($library, $top, $slot, self::address($library, $results) + $slot[1], $value, false);
            }
            return;
        }
        if (!isset($__doria_companion_host_operations[$operation]) || $top < 0) {
            self::end("the companion called host operation " . $operation);
        }
        [$parameters, $outcomes, $index] = $__doria_companion_host_operations[$operation];
        if ($parameters !== []) {
            self::loadAll($library, $top, $parameters, self::address($library, $arguments), false);
        }
        $taken = $__doria_companion_operations[$operation](self::$calls[$top]["frame"]);
        if ($outcomes === [] && $index === null) { return; }
        $base = self::address($library, $results);
        self::storeAll($library, $top, $outcomes, $base, false);
        if ($index !== null) { self::write($library, $base + $index, pack("l", $taken)); }
    }

    /** Operation 0: holds the output the companion hands over and answers with its token. */
    private static function accept(FFI $library, int $top, $arguments, $results): void
    {
        $address = self::address($library, $arguments);
        $offset = $address - self::$calls[$top]["outputs"];
        $slot = null;
        foreach (self::$calls[$top]["slots"] as $candidate) {
            if ($candidate[1] === $offset) { $slot = $candidate; }
        }
        if ($slot === null) { self::end("operation 0 names no output slot"); }
        $value = self::load($library, $top, $slot, $address, false);
        $token = 0;
        if ($value !== null) {
            self::$calls[$top]["accepted"][] = $value;
            $token = count(self::$calls[$top]["accepted"]);
            if ($slot[2] === "b") {
                // A region the companion returns over the buffer it handed
                // over views the value the host built from it.
                $content = unpack("Q2", FFI::string(self::pointer($library, $address), 16));
                self::$calls[$top]["views"][] = [$content[1], $content[2], $slot[3][1][2],
                    $value instanceof __DoriaBytes ? ["bytes", $value] : ["local", $slot[0]], null];
            }
        }
        self::write($library, self::address($library, $results), pack("Q", $token));
    }

    /** The panic sink: renders the companion's panic as a native one does and ends the process. */
    public static function panic($frame, $code, int $codeLength, $message, int $messageLength,
        $facts, int $factCount): void
    {
        global $__doria_sources;
        $text = static fn ($data, int $length): string =>
            ($data === null || FFI::isNull($data) || $length === 0) ? "" : FFI::string($data, $length);
        $frames = [];
        $site = null;
        while ($frame !== null && !FFI::isNull($frame)) {
            $record = $frame[0];
            $path = $text($record->source_path, $record->source_path_length);
            $source = $text($record->source_text, $record->source_text_length);
            $start = $record->active_span_start;
            $end = $record->active_span_end;
            $line = substr_count(substr($source, 0, $start), "\n") + 1;
            $frames[] = [$text($record->function_name, $record->function_name_length), $path, $start, $end, $line];
            if ($site === null) {
                $site = [$path, $start, $end];
            }
            $frame = $record->parent;
        }
        $location = static function (string $path, int $offset) use ($__doria_sources): int {
            foreach ($__doria_sources as $id => [$sourcePath]) {
                if ($sourcePath === $path) { return $id * 4294967296 + $offset; }
            }
            return 0;
        };
        $values = [];
        for ($index = 0; $index < $factCount; $index++) {
            $fact = $facts[$index];
            $kind = $fact->kind;
            $values[$text($fact->name, $fact->name_length)] = [match ($kind) { 1, 3, 4 => $kind, default => 2 }, match ($kind) {
                1 => (int) $fact->value,
                3 => $fact->value !== 0,
                4 => $text(self::pointer(self::$library, $fact->value), $fact->value_length),
                default => $fact->value,
            }];
        }
        $note = ($message === null || FFI::isNull($message)) ? null : $text($message, $messageLength);
        __doria_panic(
            $text($code, $codeLength),
            $site === null ? 0 : $location($site[0], $site[1]),
            $site === null ? 0 : $location($site[0], $site[2]),
            $note,
            $frames[0][0] ?? null,
            $values,
            null,
            $frames,
        );
    }

    /** Ends the process from inside a region call, where PHP cannot unwind. */
    public static function endProcess(int $status): never
    {
        fflush(__DORIA_STDOUT);
        fflush(__DORIA_STDERR);
        __DoriaNativeIo::get()->dr_v1_exit_process($status);
    }

    /** A host failure inside a region call, which cannot return to the companion. */
    private static function end(string $failure): never
    {
        fwrite(__DORIA_STDERR, "PHP companion host failure: " . $failure . "\n");
        self::endProcess(70);
    }

    /** Writes what the program wrote before control passes to code that writes for itself. */
    private static function flush(): void
    {
        @fflush(__DORIA_STDOUT);
        @fflush(__DORIA_STDERR);
    }

    private static function enter(FFI $library, FFI\CData $outputs, array $slots, array $frame): int
    {
        self::$calls[] = [
            "outputs" => self::address($library, FFI::addr($outputs)),
            "slots" => $slots,
            "accepted" => [],
            "frame" => $frame,
            "kept" => [],
            "views" => [],
            "copies" => [],
            "pins" => [],
        ];
        return count(self::$calls) - 1;
    }

    /** Writes each slot of `$slots` into the record at `$base` from its frame local. */
    private static function storeAll(FFI $library, int $top, array $slots, int $base, bool $input): void
    {
        foreach ($slots as $slot) {
            self::store($library, $top, $slot, $base + $slot[1], self::$calls[$top]["frame"][$slot[0]] ?? null, $input);
        }
    }

    /**
     * Gives each slot of `$slots` in the record at `$base` to its frame
     * local, regions last, so a region over an array output views the
     * array its local then holds. At a region's `$exit`, a string or
     * buffer slot holds the token of a value operation 0 accepted.
     */
    private static function loadAll(FFI $library, int $top, array $slots, int $base, bool $exit): void
    {
        foreach ([false, true] as $regions) {
            foreach ($slots as $slot) {
                if (($slot[2] === "r") !== $regions) { continue; }
                self::$calls[$top]["frame"][$slot[0]] = self::load($library, $top, $slot, $base + $slot[1], $exit);
            }
        }
    }

    /**
     * Writes `$value` into the slot at `$at`: a native value in its C
     * layout, and content as its address and length. The host lends a
     * string and the elements of an array as native copies for the rest of
     * the call, and byte storage in place.
     */
    private static function store(FFI $library, int $top, array $slot, int $at, mixed $value, bool $input): void
    {
        [$local, , $kind, $codec] = $slot;
        if ($kind === "n") {
            self::write($library, $at, self::encode($codec, $value));
            return;
        }
        if ($value === null) {
            self::write($library, $at, str_repeat("\0", 16));
            return;
        }
        [$data, $length] = match ($kind) {
            "t" => [self::lend($library, $top, $value), strlen($value)],
            "b" => $value instanceof __DoriaBytes
                ? [self::bytesAddress($library, $top, $value), count($value)]
                : [self::lend($library, $top, self::pack($codec[1], $value)), count($value)],
            "r" => self::lendRegion($library, $top, $codec, $value),
        };
        self::write($library, $at, pack("QQ", $data, $length));
        if ($kind === "b" && $input) {
            // The companion copies a buffer input and records the address of
            // its copy here: a region over that copy views the host's value.
            self::$calls[$top]["views"][] = [0, 0, $codec[1][2],
                $value instanceof __DoriaBytes ? ["bytes", $value] : ["local", $local], $at];
        }
    }

    /**
     * The address and length a region crosses as. A byte region crosses in
     * place; a typed array region over a PHP array, as a native copy each
     * control transfer keeps in step with the array; one over foreign
     * memory, as that memory's address.
     */
    private static function lendRegion(FFI $library, int $top, array $codec, object $region): array
    {
        $length = count($region);
        if ($region instanceof __DoriaByteRegion) {
            $data = self::bytesAddress($library, $top, $region->__doriaNativeStorage(false))
                + $region->__doriaRegionOffset();
            self::$calls[$top]["views"][] = [$data, $length, 1, ["region", $region], null];
            return [$data, $length];
        }
        $data = $region->__doriaForeignAddress();
        if ($data !== null) { return [$data, $length]; }
        [, $element, $writable] = $codec;
        $data = self::lend($library, $top, self::pack($element, $region->__doriaElements()));
        self::$calls[$top]["views"][] = [$data, $length, $element[2], ["region", $region], null];
        self::$calls[$top]["copies"][] = [$data, $element, $region, $writable];
        return [$data, $length];
    }

    /** The value a slot at `$at` holds; see `loadAll` for `$exit`. */
    private static function load(FFI $library, int $top, array $slot, int $at, bool $exit): mixed
    {
        [, , $kind, $codec] = $slot;
        if ($kind === "n") {
            return self::decode($codec, FFI::string(self::pointer($library, $at), $codec[2]));
        }
        if ($exit && $kind !== "r") {
            $token = unpack("Q", FFI::string(self::pointer($library, $at), 8))[1];
            return $token === 0 ? null : self::$calls[$top]["accepted"][$token - 1];
        }
        $content = unpack("Q2", FFI::string(self::pointer($library, $at), 16));
        [$data, $length] = [$content[1], $content[2]];
        if ($data === 0) { return null; }
        if ($kind === "t") {
            return $length === 0 ? "" : FFI::string(self::pointer($library, $data), $length);
        }
        if ($kind === "r") { return self::region($library, $top, $codec, $data, $length, $exit); }
        [$array, $element] = $codec;
        $bytes = $length === 0 ? "" : FFI::string(self::pointer($library, $data), $length * $element[2]);
        if (!$array) { return __DoriaBytes::__doriaFromText($bytes, 0, 0, ""); }
        return self::unpackElements($element, $bytes, $length);
    }

    /**
     * The region of `$length` elements at `$data`. In host storage the
     * call lent or that crossed back, it views that storage at the same
     * place; anywhere else it views memory a foreign library owns
     * (sections 10 and 23). The companion's copy of a buffer input is the
     * input's value until the region's `$exit`, and the host's storage
     * does not follow it, so before the exit a region in that copy views
     * the companion's memory in place.
     */
    private static function region(FFI $library, int $top, array $codec, int $data, int $length, bool $exit): object
    {
        [$array, $element, $writable] = $codec;
        $stride = max($element[2], 1);
        foreach (self::$calls[$top]["views"] as [$start, $count, $viewStride, $source, $slot]) {
            if ($slot !== null) {
                if (!$exit) { continue; }
                $content = unpack("Q2", FFI::string(self::pointer($library, $slot), 16));
                [$start, $count] = [$content[1], $content[2]];
                if ($start === 0) { continue; }
            }
            if (max($viewStride, 1) !== $stride || $data < $start || ($data - $start) % $stride !== 0
                || $data + $length * $stride > $start + $count * $stride) {
                continue;
            }
            $offset = intdiv($data - $start, $stride);
            return match ($source[0]) {
                "region" => $source[1]->__doriaView($offset, $length, $writable),
                "bytes" => __DoriaByteRegion::fromBytes($source[1], $offset, $length, $writable, 0, 0, ""),
                "local" => $writable
                    ? __DoriaArrayRegion::ofWritable(self::$calls[$top]["frame"][$source[1]], $offset, $length, 0, 0, "")
                    : __DoriaArrayRegion::of(self::$calls[$top]["frame"][$source[1]], $offset, $length, 0, 0, ""),
            };
        }
        if ($array) { return __DoriaArrayRegion::__doriaForeign($data, $element, $length, $writable); }
        return __DoriaByteRegion::__doriaForeign(
            __DoriaBytes::__doriaFromForeign(self::pointer($library, $data), $length), $writable);
    }

    /** Each writable copy of a host array in `$copies` gives what the companion wrote to the array. */
    private static function copyBack(FFI $library, array $copies): void
    {
        foreach ($copies as [$data, $element, $region, $writable]) {
            $count = count($region);
            if (!$writable || $count === 0) { continue; }
            $bytes = FFI::string(self::pointer($library, $data), $count * $element[2]);
            $region->__doriaReplace(self::unpackElements($element, $bytes, $count));
        }
    }

    /** Control passes from the companion to PHP: every call's writable copies give their writes back. */
    private static function toHost(FFI $library): void
    {
        foreach (self::$calls as $call) { self::copyBack($library, $call["copies"]); }
    }

    /** Control passes from PHP back to the companion: every copy takes its array's current elements. */
    private static function toCompanion(FFI $library): void
    {
        foreach (self::$calls as $call) {
            foreach ($call["copies"] as [$data, $element, $region]) {
                $bytes = self::pack($element, $region->__doriaElements());
                if ($bytes !== "") { self::write($library, $data, $bytes); }
            }
        }
    }

    /**
     * A byte region over `$length` bytes a foreign library owns at
     * `$address`, which a host operation of unsafe code builds.
     */
    public static function foreignRegion(int $address, int $length, bool $writable): __DoriaByteRegion
    {
        $library = self::get();
        return __DoriaByteRegion::__doriaForeign(
            __DoriaBytes::__doriaFromForeign(self::pointer($library, $address), $length), $writable);
    }

    /** The element of a foreign array region at `$address`, by its codec. */
    public static function element(array $codec, int $address): mixed
    {
        $library = self::get();
        return self::decode($codec, FFI::string(self::pointer($library, $address), $codec[2]));
    }

    /** Writes `$value` as the element of a foreign array region at `$address`. */
    public static function setElement(array $codec, int $address, mixed $value): void
    {
        self::write(self::get(), $address, self::encode($codec, $value));
    }

    /**
     * The pointer `$count` elements of `$scale` bytes from `$pointer`,
     * wrapping around the address space as native arithmetic does.
     */
    public static function offset(int $pointer, int $count, int $scale): int
    {
        $result = $pointer + $count * $scale;
        if (is_int($result)) { return $result; }
        return self::add($pointer, self::multiply($count, $scale));
    }

    /** `$a + $b` modulo 2^64. */
    private static function add(int $a, int $b): int
    {
        $low = ($a & 0xFFFFFFFF) + ($b & 0xFFFFFFFF);
        $high = (($a >> 32) & 0xFFFFFFFF) + (($b >> 32) & 0xFFFFFFFF) + ($low >> 32);
        return (($high & 0xFFFFFFFF) << 32) | ($low & 0xFFFFFFFF);
    }

    /** `$a * $b` modulo 2^64, sixteen bits of `$b` at a time. */
    private static function multiply(int $a, int $b): int
    {
        $result = 0;
        for ($shift = 0; $shift < 64; $shift += 16) {
            $piece = ($b >> $shift) & 0xFFFF;
            if ($piece === 0) { continue; }
            $low = ($a & 0xFFFFFFFF) * $piece;
            $high = ((($a >> 32) & 0xFFFFFFFF) * $piece) & 0xFFFFFFFF;
            $result = self::add($result, self::add($low, $high << 32) << $shift);
        }
        return $result;
    }

    /**
     * The address of a place on the host that a host operation of unsafe
     * code points at: a native copy of the place, which every control
     * transfer of the region call keeps in step with it, as for a lent
     * region. `$key` names the place, so each place has one copy.
     */
    public static function pin(string $key, array $codec, mixed &$place): int
    {
        $top = count(self::$calls) - 1;
        if (isset(self::$calls[$top]["pins"][$key])) { return self::$calls[$top]["pins"][$key]; }
        $pinned = new __DoriaPinnedPlace($place);
        $data = self::lend(self::get(), $top, self::encode($codec, $place));
        self::$calls[$top]["copies"][] = [$data, $codec, $pinned, true];
        return self::$calls[$top]["pins"][$key] = $data;
    }

    /**
     * The address of element `$index` of `$list`: the whole list is pinned,
     * so its neighbors lie at their native distance. An index out of
     * bounds panics as indexing the list does.
     */
    public static function pinElement(string $key, array $codec, array &$list, int $index,
        int $start, int $end, string $callable): int
    {
        __doria_collection_place($list, $index, false, $start, $end, $callable);
        $top = count(self::$calls) - 1;
        if (!isset(self::$calls[$top]["pins"][$key])) {
            $region = __DoriaArrayRegion::ofWritable($list, 0, count($list), 0, 0, "");
            [$data] = self::lendRegion(self::get(), $top, [true, $codec, true], $region);
            self::$calls[$top]["pins"][$key] = $data;
        }
        return self::$calls[$top]["pins"][$key] + $index * $codec[2];
    }

    /**
     * The address of element `$index` of the typed array region `$region`:
     * in foreign memory, in place; in a PHP array, in the call's native
     * copy of the region. An index out of bounds panics with P1310.
     */
    public static function regionElement(__DoriaArrayRegion $region, int $index, array $codec,
        int $start, int $end, string $callable): int
    {
        $length = count($region);
        if ($index < 0 || $index >= $length) {
            __doria_panic("P1310", $start, $end, null, $callable,
                ["index" => [1, $index], "length" => [2, $length]]);
        }
        $library = self::get();
        $top = count(self::$calls) - 1;
        $stride = $codec[1][2];
        $data = $region->__doriaForeignAddress();
        if ($data === null) {
            foreach (self::$calls[$top]["views"] as [$viewData, , , $source]) {
                if ($source[0] === "region" && $source[1] === $region) { $data = $viewData; break; }
            }
        }
        $data ??= self::lendRegion($library, $top, $codec, $region)[0];
        return $data + $index * $stride;
    }

    /** A native copy of `$bytes` the companion reads for the rest of the call; its address. */
    private static function lend(FFI $library, int $top, string $bytes): int
    {
        $buffer = $library->new("uint8_t[" . max(strlen($bytes), 1) . "]");
        if ($bytes !== "") { FFI::memcpy($buffer, $bytes, strlen($bytes)); }
        self::$calls[$top]["kept"][] = $buffer;
        return self::address($library, FFI::addr($buffer));
    }

    /**
     * The address of byte storage, which the companion reads and writes in
     * place. Empty storage has none: a byte of its own stands for it.
     */
    private static function bytesAddress(FFI $library, int $top, __DoriaBytes $bytes): int
    {
        $base = $bytes->__doriaNativeBase();
        if ($base !== null) { return self::address($library, $base); }
        if (count($bytes) === 0) { return self::lend($library, $top, ""); }
        self::end("byte storage has no native memory");
    }

    private static function pack(array $codec, array $values): string
    {
        $bytes = "";
        foreach ($values as $value) { $bytes .= self::encode($codec, $value); }
        return $bytes;
    }

    private static function unpackElements(array $codec, string $bytes, int $count): array
    {
        $values = [];
        for ($index = 0; $index < $count; $index++) {
            $values[] = self::decode($codec, substr($bytes, $index * $codec[2], $codec[2]));
        }
        return $values;
    }

    /**
     * A native value in its C layout. `$codec` is `[format, size, slotSize,
     * nullForm, payloadOffset, form, class]`: `form` is 0 for a number, 1
     * for a `bool`, 2 for an enum case (`class` lists the cases by index)
     * and 3 for an inline value (`class` names its class); `nullForm` is 0
     * for a value with no presence, 1 for a presence word then the value at
     * `payloadOffset`, and 2 for a value whose all-zero form is null.
     */
    private static function encode(array $codec, mixed $value): string
    {
        [$format, $size, $slotSize, $nullForm, $payload, $form, $class] = $codec;
        if ($value === null) { return str_repeat("\0", $slotSize); }
        $bytes = match ($form) {
            1 => pack("C", $value ? 1 : 0),
            2 => pack("l", array_search($value, $class, true)),
            3 => $size === 16
                ? pack("qq", $value->__doriaLowWord(), $value->__doriaHighWord())
                : pack("q", $value->__doriaLowWord()),
            default => pack($format, $value),
        };
        if ($nullForm === 1) { $bytes = pack("Q", 1) . str_repeat("\0", $payload - 8) . $bytes; }
        return str_pad($bytes, $slotSize, "\0");
    }

    private static function decode(array $codec, string $bytes): mixed
    {
        [$format, $size, $slotSize, $nullForm, $payload, $form, $class] = $codec;
        if ($nullForm === 1) {
            if (trim(substr($bytes, 0, 8), "\0") === "") { return null; }
            $bytes = substr($bytes, $payload);
        } elseif ($nullForm === 2 && trim(substr($bytes, 0, 8), "\0") === "") {
            return null;
        }
        $bytes = substr($bytes, 0, $size);
        return match ($form) {
            1 => unpack("C", $bytes)[1] !== 0,
            2 => $class[unpack("l", $bytes)[1]],
            3 => $size === 16
                ? $class::__doriaFromBits(unpack("q", $bytes)[1], unpack("q", $bytes, 8)[1])
                : $class::__doriaFromBits(unpack("q", $bytes)[1]),
            default => unpack($format, $bytes)[1],
        };
    }

    private static function write(FFI $library, int $address, string $bytes): void
    {
        FFI::memcpy(self::pointer($library, $address), $bytes, strlen($bytes));
    }

    /**
     * The host's frames as the native frame chain a region entry links to,
     * innermost last in `$kept`, which keeps every record and string alive.
     */
    private static function callerFrame(FFI $library, array &$kept): ?FFI\CData
    {
        global $__doria_frames, $__doria_frame_top, $__doria_diagnostic_sites;
        $parent = null;
        $bytes = static function (string $text) use ($library, &$kept): FFI\CData {
            $buffer = $library->new("uint8_t[" . max(strlen($text), 1) . "]");
            if ($text !== "") { FFI::memcpy($buffer, $text, strlen($text)); }
            $kept[] = $buffer;
            return $library->cast("uint8_t *", FFI::addr($buffer));
        };
        for ($base = 0; $base < ($__doria_frame_top ?? 0); $base += 3) {
            $origin = $base + 3 < $__doria_frame_top ? $__doria_frames[$base + 5] : $__doria_frames[$base + 1];
            $site = $__doria_diagnostic_sites[$origin] ?? ["start" => 0, "end" => 0];
            [$path, $source, $start] = __doria_source_location($site["start"]);
            [, , $end] = __doria_source_location($site["end"]);
            $record = $library->new("DrStackFrameV2");
            $record->parent = $parent;
            $name = $__doria_frames[$base];
            $record->function_name = $bytes($name);
            $record->function_name_length = strlen($name);
            $record->source_path = $bytes($path);
            $record->source_path_length = strlen($path);
            $record->source_text = $bytes($source);
            $record->source_text_length = strlen($source);
            $record->active_span_start = $start;
            $record->active_span_end = $end;
            $kept[] = $record;
            $parent = FFI::addr($record);
        }
        return $parent;
    }

    /** The address a pointer holds. */
    private static function address(FFI $library, FFI\CData $pointer): int
    {
        $cell = $library->new("void *[1]");
        $cell[0] = $pointer;
        return unpack("Q", FFI::string($cell, 8))[1];
    }

    /** A byte pointer to `$address`. */
    private static function pointer(FFI $library, int $address): FFI\CData
    {
        $cell = $library->new("uint8_t *[1]");
        FFI::memcpy($cell, pack("Q", $address), 8);
        return $cell[0];
    }
}

/**
 * A place on the host a pointer of unsafe code points at, as the one
 * element of the native copy `__DoriaCompanion::pin` keeps in step with it.
 */
final class __DoriaPinnedPlace implements Countable
{
    private mixed $place;

    public function __construct(mixed &$place)
    {
        $this->place = &$place;
    }

    public function count(): int { return 1; }

    public function __doriaElements(): array { return [$this->place]; }

    public function __doriaReplace(array $values): void { $this->place = $values[0]; }
}
"#;
