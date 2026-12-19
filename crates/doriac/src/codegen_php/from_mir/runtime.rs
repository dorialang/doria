//! Classes whose storage the Doria runtime owns.
//!
//! A runtime-owned class keeps a handle on runtime storage in private
//! members. Its PHP constructor runs the runtime factory before the
//! constructor body, its accessors give the operations that read the
//! storage the handle, and dropping the object releases the storage once.

use super::{malformed, Context, Emit};
use crate::compiler_known_stream as stream;
use crate::mir::{self, RuntimeClassPayload};

/// A class whose objects the shared PHP runtime creates around storage it
/// made: the object keeps the runtime's handle, and the Doria constructor
/// is never called.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Carrier {
    File,
    ReadinessSet,
    TransferPlan,
    TransferGroup,
    Child,
    ReadinessSource,
    PendingRequest,
}

pub(super) fn carrier(class: &mir::Class) -> Option<Carrier> {
    match class.runtime_payload {
        Some(RuntimeClassPayload::OwnedFile) => return Some(Carrier::File),
        Some(RuntimeClassPayload::ReadinessSet) => return Some(Carrier::ReadinessSet),
        Some(RuntimeClassPayload::TransferPlan) => return Some(Carrier::TransferPlan),
        Some(RuntimeClassPayload::TransferGroup) => return Some(Carrier::TransferGroup),
        Some(RuntimeClassPayload::ChildProcess) => return Some(Carrier::Child),
        Some(RuntimeClassPayload::CancellationSource) => return None,
        None => {}
    }
    if class.source_span.source != stream::SOURCE_ID {
        return None;
    }
    if class.declaration_name == stream::READINESS_SOURCE {
        Some(Carrier::ReadinessSource)
    } else if stream::is_pending_request(&class.declaration_name) {
        Some(Carrier::PendingRequest)
    } else {
        None
    }
}

/// The members of a class whose objects the runtime creates: a private
/// constructor that keeps the runtime's handle, and the factories and
/// accessors the I/O operations use.
pub(super) fn emit_carrier_members(
    context: &Context<'_>,
    carrier: Carrier,
    output: &mut String,
) -> Emit<()> {
    let members = match carrier {
        Carrier::File => FILE_MEMBERS.to_string(),
        Carrier::ReadinessSource => READINESS_SOURCE_MEMBERS.to_string(),
        Carrier::PendingRequest => PENDING_REQUEST_MEMBERS.to_string(),
        Carrier::Child => CHILD_MEMBERS.to_string(),
        Carrier::TransferGroup => {
            let mut members = TRANSFER_GROUP_MEMBERS.to_string();
            members.push_str(&next_completion(context)?);
            members
        }
        Carrier::TransferPlan => {
            let mut members = String::from(
                "    private function __construct(?FFI\\CData $plan, array $operations)
    {
        $this->__doriaTransferPlan = $plan;
        $this->__doriaTransferOperations = $operations;
    }
",
            );
            super::super::streams::emit_plan_payload_members(&mut members, 1);
            members.push_str(TRANSFER_PLAN_MEMBERS);
            members
        }
        Carrier::ReadinessSet => {
            let mut members = String::from("    private function __construct()\n    {\n    }\n");
            super::super::streams::emit_set_payload_members(&mut members, 1);
            members.push_str(READINESS_SET_MEMBERS);
            members
        }
    };
    output.push_str(&members);
    Ok(())
}

/// The members the class that keeps `payload` declares.
pub(super) fn emit_members(
    context: &Context<'_>,
    payload: RuntimeClassPayload,
    output: &mut String,
) -> Emit<()> {
    match payload {
        RuntimeClassPayload::CancellationSource => {
            let token = cancellation_token(context)?;
            let error = match context.program.classes.iter().find(|class| {
                class.declaration_name == crate::compiler_known_concurrency::CANCELLATION_ERROR
                    && class.source_span.source == crate::compiler_known_concurrency::SOURCE_ID
            }) {
                Some(class) => context.names.class_symbol(class.id)?,
                None => return super::malformed("a cancellation source without its error class"),
            };
            let message = super::super::emit_php_string_literal(
                crate::compiler_known_concurrency::CANCELLATION_NOTIFICATION_FAILURE_MESSAGE,
            );
            output.push_str(&format!(
                "    private ?{token} $__doriaCancellationToken = null;
    public function __doriaNewToken(): {token}
    {{
        return $this->__doriaCancellationToken->__doriaCopy();
    }}
    public function __doriaCancellationState(): FFI\\CData
    {{
        return $this->__doriaCancellationToken->__doriaCancellationState();
    }}
    public function __doriaCancellationRequested(): bool
    {{
        return __DoriaNativeIo::get()->dr_v1_cancellation_is_requested($this->__doriaCancellationState()) !== 0;
    }}
    public function __doriaCancel(): void
    {{
        $runtime = __DoriaNativeIo::get();
        $reason = $runtime->new('uint8_t[1]');
        $code = $runtime->new('int64_t[1]');
        $hasCode = $runtime->new('uint8_t[1]');
        $status = $runtime->dr_v1_cancellation_request($this->__doriaCancellationState(), $reason, $code, $hasCode);
        if ($status !== 0 && $status !== 1) {{ __DoriaNativeIo::fail('protocol'); }}
        if ($status === 1) {{ __doria_throw(new {error}({message}, $hasCode[0] === 0 ? null : $code[0]), 0, ''); }}
    }}
"
            ));
            Ok(())
        }
        // The carrier members serve the other runtime-owned classes.
        _ => Ok(()),
    }
}

/// The statements a constructor of the class that keeps `payload` runs
/// before its body: the runtime factory that allocates the storage.
pub(super) fn constructor_prologue(
    context: &Context<'_>,
    payload: RuntimeClassPayload,
) -> Emit<Vec<String>> {
    Ok(match payload {
        RuntimeClassPayload::CancellationSource => vec![
            "$state = __DoriaNativeIo::get()->dr_v1_cancellation_new();".into(),
            "if ($state === null || FFI::isNull($state)) { __doria_panic_at_current_site('P1601'); }"
                .into(),
            format!(
                "$this->__doriaCancellationToken = {}::__doriaFromState($state);",
                cancellation_token(context)?
            ),
        ],
        _ => Vec::new(),
    })
}

/// The statements that release the storage of an object of the class
/// that keeps `payload`, before its properties are dropped.
pub(super) fn drop_lines(payload: RuntimeClassPayload) -> Emit<Vec<String>> {
    Ok(match payload {
        RuntimeClassPayload::CancellationSource => vec![
            "$this->__doriaCancellationToken?->__doriaRelease();".into(),
            "$this->__doriaCancellationToken = null;".into(),
        ],
        RuntimeClassPayload::OwnedFile => vec![
            "$this->__doriaFileOwner?->drop();".into(),
            "$this->__doriaFileOwner = null;".into(),
        ],
        RuntimeClassPayload::ChildProcess => lines(super::super::streams::emit_child_drop),
        RuntimeClassPayload::ReadinessSet => lines(super::super::streams::emit_set_drop),
        RuntimeClassPayload::TransferPlan => lines(super::super::streams::emit_plan_drop),
        RuntimeClassPayload::TransferGroup => vec![
            "$this->__doriaTransferGroup?->close();".into(),
            "$this->__doriaTransferGroup = null;".into(),
        ],
    })
}

/// The lines a shared runtime writer writes at the first indentation.
fn lines(write: fn(&mut String, usize)) -> Vec<String> {
    let mut text = String::new();
    write(&mut text, 0);
    text.lines().map(str::to_string).collect()
}

/// The PHP class of the cancellation token the program declares.
fn cancellation_token(context: &Context<'_>) -> Emit<String> {
    match context.program.classes.iter().find(|class| {
        matches!(
            class.inline_copy_type(),
            Some(crate::inline_value::InlineValueType::CancellationToken(_))
        )
    }) {
        Some(class) => context.names.class_symbol(class.id),
        None => super::malformed("a cancellation source without its token class"),
    }
}

const FILE_MEMBERS: &str = "    private function __construct(private ?__DoriaFileOwner $__doriaFileOwner)
    {
    }

    public static function __doriaFromFileOwner(__DoriaFileOwner $owner): self
    {
        return new self($owner);
    }

    public function __doriaOwner(): __DoriaFileOwner
    {
        return $this->__doriaFileOwner ?? throw new LogicException('compiler invariant violated: consumed file was used');
    }
";

const READINESS_SOURCE_MEMBERS: &str =
    "    private function __construct(private FFI\\CData $__doriaReadinessSource)
    {
    }

    public static function __doriaFromReadinessSource(FFI\\CData $source): self
    {
        return new self($source);
    }

    public function __doriaNativeReadinessSource(): FFI\\CData
    {
        return $this->__doriaReadinessSource;
    }
";

const PENDING_REQUEST_MEMBERS: &str =
    "    private function __construct(private __DoriaPendingRequest $__doriaPendingRequest)
    {
    }

    public static function __doriaFromPendingRequest(__DoriaPendingRequest $request): self
    {
        return new self($request);
    }

    public function __doriaNativePendingRequest(): __DoriaPendingRequest
    {
        return $this->__doriaPendingRequest;
    }
";

// A pipe object lives in its child for the child's life; the child's
// runtime owner closes it.
const CHILD_MEMBERS: &str = "    private array $__doriaPipes = [null, null, null];

    private function __construct(private ?FFI\\CData $__doriaChild)
    {
    }

    public static function __doriaLaunch(string $program, bool $shell, mixed $arguments, mixed $names,
        mixed $values, mixed $removed, ?string $directory, mixed $cleanup): self
    {
        return new self(__DoriaChildProcess::launch($program, $shell, $arguments, $names, $values,
            $removed, $directory, $cleanup));
    }

    public function __doriaPipe(int $index, string $class): object
    {
        return $this->__doriaPipes[$index] ??= $class::__doriaFromFileOwner(
            __DoriaChildProcess::pipe($this->__doriaChild, $index));
    }

    public function __doriaCall(int $operation, array $words): int
    {
        return __DoriaChildProcess::call($this->__doriaChild, $operation, $words);
    }

    public function __doriaBytes(int $operation): __DoriaBytes
    {
        return __DoriaChildProcess::bytes($this->__doriaChild, $operation);
    }
";

const TRANSFER_GROUP_MEMBERS: &str = "    private function __construct(private ?__DoriaHostedTransferGroup $__doriaTransferGroup)
    {
    }

    public static function __doriaFromHostedGroup(__DoriaHostedTransferGroup $group): self
    {
        return new self($group);
    }

    public function __doriaHostedGroup(): __DoriaHostedTransferGroup
    {
        return $this->__doriaTransferGroup ?? throw new LogicException('consumed hosted transfer group');
    }
";

// Configuring consumes the plan a new plan appends to: its runtime plan and
// operations move to the new plan, and the consumed object keeps nothing.
const TRANSFER_PLAN_MEMBERS: &str = "    private static function __doriaTakeFrom(?self $previous): array
    {
        if ($previous === null) { return [null, []]; }
        $plan = $previous->__doriaTransferPlan;
        if ($plan === null) { throw new LogicException('consumed transfer plan was used'); }
        $operations = $previous->__doriaTransferOperations;
        $previous->__doriaTransferPlan = null;
        $previous->__doriaTransferOperations = [];
        return [$plan, $operations];
    }

    public static function __doriaTransfer(?self $previous, object $key, __DoriaByteRegion $region, bool $reading): self
    {
        [$plan, $operations] = self::__doriaTakeFrom($previous);
        return self::__doriaConfigure($plan, $operations, $key->__doriaNativeRegistration(), $region,
            $reading, $key->__doriaRegistrationIdentity());
    }

    public static function __doriaWatchSource(?self $previous, object $identity): self
    {
        [$plan, $operations] = self::__doriaTakeFrom($previous);
        return self::__doriaWatch($plan, $operations, $identity->__doriaLowWord());
    }

    public function __doriaKey(int $position, int $kind, string $class): object
    {
        $runtime = __DoriaNativeIo::get();
        $key = $runtime->new('int64_t[2]');
        $message = $runtime->new('DrStringV1 *[1]');
        $path = $runtime->new('DrStringV1 *[1]');
        $system = $runtime->new('int64_t[1]');
        $transferred = $runtime->new('size_t[1]');
        $meta = $runtime->new('uint64_t[1]');
        $code = $runtime->dr_v1_checked_transfer_plan_key(null, $this->__doriaTransferPlan, $position, $kind, $key, $message, $path, $system, $transferred, $meta);
        try {
            if ($code === 0) { return $class::__doriaFromTransferKey($key[0], $key[1]); }
            if ($code !== 1) { __DoriaNativeIo::fail('protocol'); }
            __doria_throw_io_facts(__DoriaStdIoIoOperation::Access, __DoriaStdIoIoTarget::__doriaCaseTransferPlan(),
                __doria_native_io_reason(($meta[0] >> 16) & 255),
                ($meta[0] & (1 << 32)) === 0 ? null : $system[0], null, 0, '');
        } finally {
            foreach ([$message[0], $path[0]] as $string) {
                if ($string !== null && !FFI::isNull($string)) { $runtime->dr_v1_string_release($string); }
            }
        }
    }
";

// Registration moves the stream into the set. The set keeps each member with
// the names of the stream methods the runtime calls back.
const READINESS_SET_MEMBERS: &str = "    public static function __doriaNew(): self
    {
        $set = new self();
        $runtime = __DoriaNativeIo::get();
        $set->__doriaReadinessStatus = $runtime->new('DrIoStatusV1');
        $set->__doriaReadinessStatusAddress = FFI::addr($set->__doriaReadinessStatus);
        $set->__doriaReadinessKey = $runtime->new('int64_t[2]');
        $status = $set->__doriaReadinessStatus;
        $owner = $runtime->dr_v1_readiness_set_new(null, $set->__doriaReadinessStatusAddress);
        if ($owner === null || FFI::isNull($owner)) {
            __doria_throw_io_facts(__DoriaStdIoIoOperation::Register, __DoriaStdIoIoTarget::__doriaCaseReadinessSet(),
                __doria_native_io_reason($status->reason), $status->has_system_code === 0 ? null : $status->system_code, null, 0, '');
        }
        $set->__doriaReadinessSet = $owner;
        return $set;
    }

    public function __doriaRegister(object $taken, string $class, string $getter, bool $pendingRead,
        bool $pendingWrite, ?string $prepareRead, ?string $completeRead, ?string $prepareWrite,
        ?string $completeWrite, int $fields): object
    {
        try {
            $runtime = __DoriaNativeIo::get();
            $status = $this->__doriaReadinessStatus;
            $nativeKey = $this->__doriaReadinessKey;
            $source = $taken->$getter()->__doriaNativeReadinessSource();
            $code = $pendingRead || $pendingWrite
                ? $runtime->dr_v1_readiness_set_add_host_pending_source($this->__doriaReadinessSet, $source,
                    (int) $pendingRead, (int) $pendingWrite, $nativeKey, $this->__doriaReadinessStatusAddress)
                : $runtime->dr_v1_readiness_set_add_source($this->__doriaReadinessSet, $source, $nativeKey,
                    $this->__doriaReadinessStatusAddress);
            if ($code !== 0 && $code !== 3) { __DoriaNativeIo::fail('protocol'); }
            if ($code === 3) {
                __doria_throw_io_facts(__DoriaStdIoIoOperation::Register, __DoriaStdIoIoTarget::__doriaCaseReadinessSet(),
                    __doria_native_io_reason($status->reason), $status->has_system_code === 0 ? null : $status->system_code, null, 0, '');
            }
            $key = $class::__doriaFromRegistration($nativeKey[0], $nativeKey[1]);
            $identity = $key->__doriaRegistrationIdentity();
            $this->__doriaReadinessMembers[$identity] = $taken;
            $this->__doriaReadinessPendingMembers[$identity] = new __DoriaPendingMember(
                $this->__doriaReadinessMembers[$identity], $getter, $prepareRead, $completeRead, $prepareWrite, $completeWrite, $fields);
            $taken = null;
            return $key;
        } finally {
            __doria_drop_value($taken);
        }
    }

    private function __doriaFind(object $key, bool $removing): string
    {
        $runtime = __DoriaNativeIo::get();
        $status = $this->__doriaReadinessStatus;
        $nativeKey = $this->__doriaReadinessKey;
        $key->__doriaWriteNativeRegistration($nativeKey);
        $code = $removing
            ? $runtime->dr_v1_readiness_set_remove_source($this->__doriaReadinessSet, $nativeKey, $this->__doriaReadinessStatusAddress)
            : $runtime->dr_v1_readiness_set_get_source($this->__doriaReadinessSet, $nativeKey, $this->__doriaReadinessStatusAddress);
        if ($code !== 0 && $code !== 3) { __DoriaNativeIo::fail('protocol'); }
        if ($code === 3) {
            __doria_throw_io_facts($removing ? __DoriaStdIoIoOperation::Unregister : __DoriaStdIoIoOperation::Access,
                __DoriaStdIoIoTarget::__doriaCaseReadinessSet(),
                __doria_native_io_reason($status->reason), $status->has_system_code === 0 ? null : $status->system_code, null, 0, '');
        }
        $identity = $key->__doriaRegistrationIdentity();
        if (!array_key_exists($identity, $this->__doriaReadinessMembers)) { __DoriaNativeIo::fail('protocol'); }
        return $identity;
    }

    public function __doriaUnregister(object $key): object
    {
        $identity = $this->__doriaFind($key, true);
        $stream = $this->__doriaReadinessMembers[$identity];
        unset($this->__doriaReadinessPendingMembers[$identity]);
        unset($this->__doriaReadinessMembers[$identity]);
        return $stream;
    }

    public function __doriaMember(object $key): object
    {
        return $this->__doriaReadinessMembers[$this->__doriaFind($key, false)];
    }

    public function __doriaBegin(object $plan, string $class, ?object $deadline, ?object $cancellation): object
    {
        try {
            return $class::__doriaFromHostedGroup($plan->__doriaBegin($this->__doriaReadinessSet,
                $this->__doriaReadinessPendingMembers, $deadline, $cancellation));
        } finally {
            if (__doria_cleanup_enabled()) { __doria_drop_value($plan); }
        }
    }
";

/// The standard library enum `name` declares, when the program uses it.
fn stream_enum<'a>(context: &Context<'a>, name: &str) -> Option<&'a mir::EnumDefinition> {
    context.program.enums.iter().find(|definition| {
        definition.name == name && definition.source_span.source == stream::SOURCE_ID
    })
}

/// The tag of case `case` of `definition`.
fn case_tag(definition: &mir::EnumDefinition, case: &str) -> Emit<String> {
    match definition
        .cases
        .iter()
        .find(|candidate| candidate.name == case)
    {
        Some(found) => Ok(found.tag.to_string()),
        None => malformed(format!("{} has no case {case}", definition.name)),
    }
}

/// The transfer group's wait for its next completion, which reports the
/// completion as the standard library's `TransferWaitResult`. A program
/// that never waits uses none of its enums.
fn next_completion(context: &Context<'_>) -> Emit<String> {
    use crate::native_abi::{TRANSFER_KIND_READ, TRANSFER_KIND_WATCH, TRANSFER_KIND_WRITE};
    let (Some(wait), Some(result), Some(completion_enum), Some(read), Some(write)) = (
        stream_enum(context, "Doria\\Std\\Io\\Wait"),
        stream_enum(context, "Doria\\Std\\Io\\TransferWaitResult"),
        stream_enum(context, "Doria\\Std\\Io\\TransferCompletion"),
        stream_enum(context, "Doria\\Std\\Io\\ReadOutcome"),
        stream_enum(context, "Doria\\Std\\Io\\WriteOutcome"),
    ) else {
        return Ok(String::new());
    };
    let (Some(wait_type), Some(result_type)) = (wait.payload_type(), result.payload_type()) else {
        return malformed("a transfer wait enum has no payload type");
    };
    let wait_type = mir::Type::PayloadEnum(wait_type);
    let result_type = mir::Type::PayloadEnum(result_type);
    let wait_layout = super::fields::fields(context, wait_type)?;
    let result_layout = super::fields::fields(context, result_type)?;
    let waits: Vec<String> = wait_layout
        .iter()
        .map(|field| format!("$wait{}", field.suffix))
        .collect();
    let results: Vec<String> = result_layout
        .iter()
        .map(|field| format!("$result{}", field.suffix))
        .collect();
    let wait_at =
        |path: &str| -> Emit<&str> { Ok(&waits[super::fields::position(&wait_layout, path)?]) };
    let at =
        |path: &str| -> Emit<&str> { Ok(&results[super::fields::position(&result_layout, path)?]) };
    let completion = "Completed.completion/";
    let outcome = |definition, kind: &str, cases: &[&str], count: &str| -> Emit<String> {
        let mut arms = Vec::new();
        for (tag, case) in cases.iter().enumerate() {
            let count = if tag == 0 {
                format!(
                    " {} = $group->outcome->count;",
                    at(&format!("{completion}{kind}.outcome/{}.{count}", cases[0]))?
                )
            } else {
                String::new()
            };
            arms.push(format!(
                "case {tag}: {} = {};{count} break;",
                at(&format!("{completion}{kind}.outcome/case"))?,
                case_tag(definition, case)?
            ));
        }
        // The runtime's outcome tags follow the cases' order.
        Ok(format!(
            "if ($code === 0) {{ switch ($group->outcome->tag) {{ {} default: __DoriaNativeIo::fail('protocol'); }} }}",
            arms.join(" ")
        ))
    };
    let mut clear = String::new();
    for output in &results[1..] {
        clear.push_str(&format!("        {output} = null;\n"));
    }
    let outputs: Vec<String> = results[1..]
        .iter()
        .map(|output| format!("mixed &{output} = null"))
        .collect();
    let inputs: Vec<String> = waits.iter().map(|wait| format!("mixed {wait}")).collect();
    let unbox_wait = super::fields::unboxed(context, wait_type, "$wait", &waits[1..])?;
    let boxed_result = super::fields::boxed(context, result_type, &results)?;
    // The runtime's wait codes: 0 returns at once, 1 waits a duration, 2
    // until a deadline and 3 without end.
    Ok(format!(
        "
    /** The next completion, with the wait and the result in their fields. */
    public function __doriaNextCompletionFields({parameters}): int
    {{
{clear}        $group = $this->__doriaHostedGroup();
        if ({wait_case} === {for_tag}) {{ $code = $group->observeWait(1, {duration}); }}
        elseif ({wait_case} === {until_tag}) {{ $code = $group->observeWait(2, {deadline}); }}
        elseif ({wait_case} === {indefinite_tag}) {{ $code = $group->observeWait(3, null); }}
        else {{ $code = $group->observeWait(0, null); }}
        if ($code === 5) {{ return {exhausted}; }}
        if ($code === 6) {{ return {timed_out}; }}
        // 0 carries an outcome, 4 a transfer with none, 9 a completed watch.
        if ($code !== 0 && $code !== 4 && $code !== 9) {{ __DoriaNativeIo::fail('protocol'); }}
        $kind = $group->completionKind();
        $key = $group->observed($kind);
        if ($key === null || ($kind === {TRANSFER_KIND_WATCH}) !== ($code === 9)) {{ __DoriaNativeIo::fail('protocol'); }}
        if ($kind === {TRANSFER_KIND_WATCH}) {{
            {completion_case} = {ready_tag};
            {ready_key} = $key;
        }} elseif ($kind === {TRANSFER_KIND_READ}) {{
            {completion_case} = {read_tag};
            {read_key} = $key;
            {read_outcome}
        }} elseif ($kind === {TRANSFER_KIND_WRITE}) {{
            {completion_case} = {write_tag};
            {write_key} = $key;
            {write_outcome}
        }} else {{
            __DoriaNativeIo::fail('protocol');
        }}
        return {completed};
    }}

    public function __doriaNextCompletion(object $wait): object
    {{
        {wait_first} = {unbox_wait};
        {result_first} = $this->__doriaNextCompletionFields({wait_arguments}, {result_arguments});
        return {boxed_result};
    }}
",
        parameters = inputs.into_iter().chain(outputs).collect::<Vec<_>>().join(", "),
        wait_case = waits[0],
        wait_first = waits[0],
        duration = wait_at("For.duration")?,
        deadline = wait_at("Until.deadline")?,
        for_tag = case_tag(wait, "For")?,
        until_tag = case_tag(wait, "Until")?,
        indefinite_tag = case_tag(wait, "Indefinite")?,
        exhausted = case_tag(result, "Exhausted")?,
        timed_out = case_tag(result, "TimedOut")?,
        completed = case_tag(result, "Completed")?,
        completion_case = at(&format!("{completion}case"))?,
        ready_tag = case_tag(completion_enum, "Ready")?,
        ready_key = at(&format!("{completion}Ready.key"))?,
        read_tag = case_tag(completion_enum, "Read")?,
        read_key = at(&format!("{completion}Read.key"))?,
        read_outcome = outcome(read, "Read", &["Data", "WouldBlock", "EndOfStream", "TimedOut"], "byteCount")?,
        write_tag = case_tag(completion_enum, "Write")?,
        write_key = at(&format!("{completion}Write.key"))?,
        write_outcome = outcome(write, "Write", &["Accepted", "WouldBlock"], "byteCount")?,
        result_first = results[0],
        wait_arguments = waits.join(", "),
        result_arguments = results[1..].join(", "),
    ))
}

impl super::body::Walk<'_, '_> {
    /// The object of an operation whose operand is held in fields: the
    /// runtime gives the result in fields, which build the object.
    fn boxed_io(&mut self, operation: &mir::CheckedIoOperation) -> Emit<String> {
        let Some(ty) = io_result(operation) else {
            return malformed("an I/O operation in fields gives no value");
        };
        let fields = self.io_fields(operation, ty, None)?;
        super::fields::boxed(self.context, ty, &fields)
    }

    /// The result of an I/O operation in its fields: the runtime's methods
    /// that take regions and give outcomes in their fields. The variables
    /// of `into` receive the fields after the first when given.
    pub(super) fn io_fields(
        &mut self,
        operation: &mir::CheckedIoOperation,
        ty: mir::Type,
        into: Option<&[String]>,
    ) -> Emit<Vec<String>> {
        use mir::CheckedIoOperation as Io;
        let layout = super::fields::fields(self.context, ty)?;
        // An outcome holds its case and, in its first case, a count.
        let outcome = |layout: &[super::fields::Field]| layout.len() == 2;
        match operation {
            Io::ReadOwnedFile {
                file, destination, ..
            }
            | Io::WriteOwnedFile {
                file,
                source: destination,
                ..
            } if outcome(&layout) => {
                let method = if matches!(operation, Io::ReadOwnedFile { .. }) {
                    "readFields"
                } else {
                    "writeFields"
                };
                let file = self.local(*file)?;
                let region = self.local_fields(*destination, None)?;
                let outputs = self.outputs(ty, into)?;
                Ok(std::iter::once(format!(
                    "{file}->__doriaOwner()->{method}({}, {})",
                    region.join(", "),
                    outputs.join(", ")
                ))
                .chain(outputs)
                .collect())
            }
            Io::TransferStandardBytes { stream, region, .. } if outcome(&layout) => {
                let region = self.local_fields(*region, None)?;
                let outputs = self.outputs(ty, into)?;
                Ok(std::iter::once(format!(
                    "__DoriaNativeStandardIo::get()->transferFields({}, {}, {}, {})",
                    stream.runtime_tag(),
                    stream.is_input(),
                    region.join(", "),
                    outputs.join(", ")
                ))
                .chain(outputs)
                .collect())
            }
            Io::PendingRequestOutcome {
                request,
                outcome: kind,
            } if outcome(&layout) => {
                let method = format!("{}Fields", self.outcome_method(kind.id)?);
                let request = self.local(*request)?;
                let outputs = self.outputs(ty, into)?;
                Ok(std::iter::once(format!(
                    "{request}->__doriaNativePendingRequest()->{method}({})",
                    outputs.join(", ")
                ))
                .chain(outputs)
                .collect())
            }
            Io::ObserveTransferGroup { group, wait, .. } => {
                let group = self.local(*group)?;
                let wait = self.local_fields(*wait, None)?;
                let outputs = self.outputs(ty, into)?;
                Ok(std::iter::once(format!(
                    "{group}->__doriaNextCompletionFields({}, {})",
                    wait.join(", "),
                    outputs.join(", ")
                ))
                .chain(outputs)
                .collect())
            }
            Io::TransferGroupReadRegion { group, key } => {
                let group = self.local(*group)?;
                let key = self.local(*key)?;
                let outputs = self.outputs(ty, into)?;
                Ok(std::iter::once(format!(
                    "{group}->__doriaHostedGroup()->readRegionFields({key}, {})",
                    outputs.join(", ")
                ))
                .chain(outputs)
                .collect())
            }
            _ => {
                let object = self.runtime_io(operation)?;
                self.unbox(ty, &object, into)
            }
        }
    }

    /// An I/O operation on a runtime-owned object, as a PHP expression.
    pub(super) fn runtime_io(&mut self, operation: &mir::CheckedIoOperation) -> Emit<String> {
        use mir::CheckedIoOperation as Io;
        Ok(match operation {
            Io::OpenOwnedFile {
                path,
                class,
                creation,
                mode,
            } => {
                let definition = self.context.class(*class)?;
                let Some(kind) = stream::FileKind::for_name(&definition.declaration_name) else {
                    return malformed("a file opens as a class that owns no file");
                };
                let mut arguments = vec![kind.access_tag().to_string(), self.string(path)?];
                for option in [creation, mode].into_iter().flatten() {
                    arguments.push(self.local(*option)?);
                }
                format!(
                    "{}::__doriaFromFileOwner(__DoriaFileOwner::open({}))",
                    self.context.names.class_symbol(*class)?,
                    arguments.join(", ")
                )
            }
            Io::ReadOwnedFile { destination, .. }
            | Io::WriteOwnedFile {
                source: destination,
                ..
            } if self.fields.contains_key(destination) => {
                return self.boxed_io(operation);
            }
            Io::ReadOwnedFile {
                file, destination, ..
            } => format!(
                "{}->__doriaOwner()->read({})",
                self.local(*file)?,
                self.local(*destination)?
            ),
            Io::WriteOwnedFile { file, source, .. } => format!(
                "{}->__doriaOwner()->write({})",
                self.local(*file)?,
                self.local(*source)?
            ),
            Io::CloseOwnedFile { file } => {
                format!("{}->__doriaOwner()->close()", self.local(*file)?)
            }
            Io::ControlOwnedFile { file, control } => {
                let owner = format!("{}->__doriaOwner()", self.local(*file)?);
                use mir::FileControlOperation as Control;
                match control {
                    Control::SynchronizeData => format!(
                        "{owner}->synchronize({}, __DoriaStdIoIoOperation::SynchronizeData)",
                        control.tag()
                    ),
                    Control::SynchronizeMetadata => format!(
                        "{owner}->synchronize({}, __DoriaStdIoIoOperation::SynchronizeMetadata)",
                        control.tag()
                    ),
                    Control::SetLength { length } => {
                        format!("{owner}->setLength({})", self.local(*length)?)
                    }
                    Control::Seek { offset, origin } => format!(
                        "{owner}->seek({}, {})",
                        self.local(*offset)?,
                        self.local(*origin)?
                    ),
                    Control::Position | Control::Length => {
                        format!("{owner}->inspect({})", control.tag())
                    }
                    Control::Lock { mode } => {
                        format!("{owner}->lock({}, true)", self.local(*mode)?)
                    }
                    Control::TryLock { mode } => {
                        format!("{owner}->lock({}, false)", self.local(*mode)?)
                    }
                    Control::Unlock => format!("{owner}->unlock(false)"),
                    Control::AbandonLock => format!("{owner}->unlock(true)"),
                    Control::CloseInput => format!("{owner}->closeInput()"),
                }
            }
            Io::PreparePendingFile {
                file,
                request,
                region,
            } if self.fields.contains_key(region) => {
                let region = self.local_fields(*region, None)?;
                format!(
                    "{}->__doriaOwner()->prepareFields({}->__doriaNativePendingRequest(), {})",
                    self.local(*file)?,
                    self.local(*request)?,
                    region.join(", ")
                )
            }
            Io::PreparePendingStandard {
                stream,
                request,
                region,
            } if self.fields.contains_key(region) => {
                let region = self.local_fields(*region, None)?;
                format!(
                    "{}->__doriaNativePendingRequest()->configureStandard({}, {})",
                    self.local(*request)?,
                    stream.runtime_tag(),
                    region.join(", ")
                )
            }
            Io::PreparePendingFile {
                file,
                request,
                region,
            } => format!(
                "{}->__doriaOwner()->prepare({}->__doriaNativePendingRequest(), {}, {})",
                self.local(*file)?,
                self.local(*request)?,
                self.local(*region)?,
                self.reads_into(*request)?
            ),
            Io::PreparePendingStandard {
                stream,
                request,
                region,
            } => {
                let region = self.local(*region)?;
                format!(
                    "{}->__doriaNativePendingRequest()->configureStandard({}, {region}->__doriaNativeStorage({}), {region}->__doriaRegionOffset(), count({region}))",
                    self.local(*request)?,
                    stream.runtime_tag(),
                    stream.is_input()
                )
            }
            Io::PendingRequestOutcome { request, outcome } => format!(
                "{}->__doriaNativePendingRequest()->{}()",
                self.local(*request)?,
                self.outcome_method(outcome.id)?
            ),
            Io::TransferStandardBytes { region, .. } if self.fields.contains_key(region) => {
                return self.boxed_io(operation);
            }
            Io::ObserveTransferGroup { wait, .. } if self.fields.contains_key(wait) => {
                return self.boxed_io(operation);
            }
            Io::TransferStandardBytes { stream, region, .. } => {
                format!(
                    "__DoriaNativeStandardIo::get()->transfer({}, {}, {})",
                    stream.runtime_tag(),
                    stream.is_input(),
                    self.local(*region)?
                )
            }
            Io::NewReadinessSet { class } => {
                format!("{}::__doriaNew()", self.context.names.class_symbol(*class)?)
            }
            Io::RegisterReadinessStream { set, stream, key } => {
                use crate::compiler_known_stream::StreamOperation as Operation;
                let Some(receiver) = self.function.locals.get(stream.0).map(|local| local.ty)
                else {
                    return malformed("a registration names a missing stream");
                };
                let method = |operation| -> Emit<Option<String>> {
                    match self.context.program.stream_callback(receiver, operation) {
                        Some(plan) => Ok(Some(
                            self.context
                                .names
                                .interface_method(plan.interface, plan.slot)?,
                        )),
                        None => Ok(None),
                    }
                };
                let Some(getter) = method(Operation::ReadinessSource)? else {
                    return malformed("a registered stream has no readiness source");
                };
                let mut dispatch = Vec::new();
                // How each callback's boundary takes its region (the
                // parameter after the receiver and the request) and gives
                // a completion's outcome; see `__DoriaPendingMember`.
                let mut fields = 0;
                for (bit, result, operation) in [
                    (1, 0, Operation::PrepareRead),
                    (2, 16, Operation::CompleteRead),
                    (4, 0, Operation::PrepareWrite),
                    (8, 32, Operation::CompleteWrite),
                ] {
                    dispatch.push(method(operation)?.map_or_else(
                        || "null".to_string(),
                        |name| super::super::emit_php_string_literal(&name),
                    ));
                    let boundary = self
                        .context
                        .program
                        .stream_callback(receiver, operation)
                        .and_then(|plan| {
                            self.context.interface_boundary(plan.interface, plan.slot)
                        });
                    if let Some(boundary) = boundary {
                        if boundary.parameter(2) {
                            fields |= bit;
                        }
                        if boundary.returns {
                            fields |= result;
                        }
                    }
                }
                dispatch.push(fields.to_string());
                let pending_read = dispatch[0] != "null";
                let pending_write = dispatch[2] != "null";
                format!(
                    "{}->__doriaRegister({}, {}::class, {}, {pending_read}, {pending_write}, {})",
                    self.local(*set)?,
                    self.operand_local(*stream, true)?,
                    self.context.names.inline_symbol(*key)?,
                    super::super::emit_php_string_literal(&getter),
                    dispatch.join(", ")
                )
            }
            Io::UnregisterReadinessStream { set, key, .. } => format!(
                "{}->__doriaUnregister({})",
                self.local(*set)?,
                self.local(*key)?
            ),
            Io::BorrowReadinessStream { set, key, .. } => format!(
                "{}->__doriaMember({})",
                self.local(*set)?,
                self.local(*key)?
            ),
            Io::BeginTransferGroup {
                class,
                set,
                plan,
                deadline,
                cancellation,
            } => format!(
                "{}->__doriaBegin({}, {}::class, {}, {})",
                self.local(*set)?,
                self.operand_local(*plan, true)?,
                self.context.names.class_symbol(*class)?,
                self.local(*deadline)?,
                self.local(*cancellation)?
            ),
            Io::TransferPlanKey {
                plan,
                position,
                key,
            } => format!(
                "{}->__doriaKey({}, {}, {}::class)",
                self.local(*plan)?,
                self.local(*position)?,
                transfer_kind(*key)?,
                self.context.names.inline_symbol(*key)?
            ),
            Io::ConfigureTransferPlan {
                class,
                previous,
                key,
                region,
                reading,
            } => format!(
                "{}::__doriaTransfer({}, {}, {}, {reading})",
                self.context.names.class_symbol(*class)?,
                self.previous_plan(*previous)?,
                self.local(*key)?,
                self.local(*region)?
            ),
            Io::WatchTransferPlan {
                class,
                previous,
                identity,
                ..
            } => format!(
                "{}::__doriaWatchSource({}, {})",
                self.context.names.class_symbol(*class)?,
                self.previous_plan(*previous)?,
                self.local(*identity)?
            ),
            Io::ObserveTransferGroup { group, wait, .. } => format!(
                "{}->__doriaNextCompletion({})",
                self.local(*group)?,
                self.local(*wait)?
            ),
            Io::ResubmitTransfer {
                group,
                key,
                reading,
                offset,
                length,
            } => format!(
                "{}->__doriaHostedGroup()->resubmit({}, {reading}, {}, {})",
                self.local(*group)?,
                self.local(*key)?,
                self.local(*offset)?,
                self.local(*length)?
            ),
            Io::ResubmitWatch { group, key } => format!(
                "{}->__doriaHostedGroup()->resubmitWatch({})",
                self.local(*group)?,
                self.local(*key)?
            ),
            Io::TransferGroupReadRegion { group, key } => format!(
                "{}->__doriaHostedGroup()->readRegion({})",
                self.local(*group)?,
                self.local(*key)?
            ),
            Io::Process {
                operation,
                process,
                arguments,
                class,
            } => self.process(*operation, *process, arguments, *class)?,
            Io::ReadLine { .. }
            | Io::ReadFile { .. }
            | Io::ReadStdinBytes
            | Io::WriteFile { .. }
            | Io::WriteStream { .. } => {
                return malformed("a standard I/O operation reached the runtime-owned classes")
            }
        })
    }

    /// The statement that completes a pending request with `outcome`.
    pub(super) fn complete_pending_request(
        &mut self,
        request: mir::LocalId,
        outcome: mir::LocalId,
    ) -> Emit<String> {
        let method = if self.reads_into(request)? {
            "completeRead"
        } else {
            "completeWrite"
        };
        if let Some(fields) = self.field_variables(outcome) {
            return Ok(format!(
                "{}->__doriaNativePendingRequest()->{method}Fields({});",
                self.local(request)?,
                fields.join(", ")
            ));
        }
        Ok(format!(
            "{}->__doriaNativePendingRequest()->{method}({});",
            self.local(request)?,
            self.local(outcome)?
        ))
    }

    /// Whether `request` is a read request: the transfer fills the region.
    fn reads_into(&self, request: mir::LocalId) -> Emit<bool> {
        match self.function.locals.get(request.0).map(|local| local.ty) {
            Some(mir::Type::Class(class)) => {
                Ok(self.context.class(class)?.declaration_name == stream::READ_REQUEST)
            }
            _ => malformed("a pending request is not a request object"),
        }
    }

    /// The pending request's method that reports the outcome enum `outcome`.
    fn outcome_method(&self, outcome: crate::enums::EnumId) -> Emit<&'static str> {
        match self.context.program.enums.get(outcome.0) {
            Some(definition) if definition.name == "Doria\\Std\\Io\\ReadOutcome" => {
                Ok("readOutcome")
            }
            Some(definition) if definition.name == "Doria\\Std\\Io\\WriteOutcome" => {
                Ok("writeOutcome")
            }
            _ => malformed("a pending request reports an outcome that is no transfer outcome"),
        }
    }

    /// The plan a new plan appends to, which the new plan consumes.
    fn previous_plan(&self, previous: Option<mir::LocalId>) -> Emit<String> {
        match previous {
            Some(previous) => self.operand_local(previous, true),
            None => Ok("null".into()),
        }
    }

    fn process(
        &mut self,
        operation: stream::ProcessFunction,
        process: Option<mir::LocalId>,
        arguments: &[mir::LocalId],
        class: Option<crate::class_layout::ClassId>,
    ) -> Emit<String> {
        use stream::ProcessFunction as Process;
        let arguments = arguments
            .iter()
            .map(|argument| self.local(*argument))
            .collect::<Emit<Vec<_>>>()?;
        let class = match class {
            Some(class) => Some(self.context.names.class_symbol(class)?),
            None => None,
        };
        if operation == Process::Launch {
            let Some(class) = class else {
                return malformed("a launch names no child class");
            };
            return Ok(format!("{class}::__doriaLaunch({})", arguments.join(", ")));
        }
        let Some(process) = process else {
            return malformed("a child operation has no child");
        };
        let process = self.local(process)?;
        let tag = operation.tag();
        Ok(match operation {
            Process::Launch => unreachable!("handled above"),
            Process::InputPipe | Process::OutputPipe | Process::ErrorsPipe => {
                let Some(class) = class else {
                    return malformed("a pipe names no pipe class");
                };
                format!(
                    "{process}->__doriaPipe({}, {class}::class)",
                    tag - Process::InputPipe.tag()
                )
            }
            Process::Id | Process::Finish | Process::Status | Process::Terminate | Process::Release => {
                format!("{process}->__doriaCall({tag}, [{}])", arguments.join(", "))
            }
            Process::WaitUntil => match arguments.first() {
                Some(deadline) => format!(
                    "{process}->__doriaCall({tag}, [{deadline}->__doriaLowWord(), {deadline}->__doriaHighWord()]) === 1"
                ),
                None => return malformed("a wait names no deadline"),
            },
            Process::Truncated => format!("{process}->__doriaCall({tag}, []) === 1"),
            Process::CapturedOutput | Process::CapturedErrors => {
                format!("{process}->__doriaBytes({tag})")
            }
        })
    }
}

/// The runtime's kind of transfer a plan key names.
pub(super) fn transfer_kind(key: crate::inline_value::InlineValueType) -> Emit<u8> {
    use crate::inline_value::InlineValueType as Key;
    use crate::native_abi::{TRANSFER_KIND_READ, TRANSFER_KIND_WATCH, TRANSFER_KIND_WRITE};
    match key {
        Key::ReadTransferKey(_) => Ok(TRANSFER_KIND_READ),
        Key::WriteTransferKey(_) => Ok(TRANSFER_KIND_WRITE),
        Key::WatchKey(_) => Ok(TRANSFER_KIND_WATCH),
        _ => malformed("a plan key is no transfer key"),
    }
}

/// The type of the value an I/O operation in fields gives.
fn io_result(operation: &mir::CheckedIoOperation) -> Option<mir::Type> {
    use mir::CheckedIoOperation as Io;
    match operation {
        Io::ReadOwnedFile { outcome, .. }
        | Io::WriteOwnedFile { outcome, .. }
        | Io::TransferStandardBytes { outcome, .. }
        | Io::ObserveTransferGroup { outcome, .. } => Some(mir::Type::PayloadEnum(*outcome)),
        _ => None,
    }
}
