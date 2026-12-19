//! Ordinary PHP dispatch over the shared native transfer controller. These
//! carriers borrow existing receivers and regions; they never own an I/O source.

use super::php_type_symbol;

pub(super) fn emit_runtime(output: &mut String) {
    let mut runtime = RUNTIME.to_string();
    for name in [
        "ReadRequest",
        "WriteRequest",
        "ReadOutcome",
        "WriteOutcome",
        "ReadTransferKey",
        "WriteTransferKey",
        "WatchKey",
        "TransferCompletion",
        "TransferWaitResult",
    ] {
        runtime = runtime.replace(
            &format!("__Doria{name}"),
            &php_type_symbol(&format!("Doria\\Std\\Io\\{name}")),
        );
    }
    output.push_str(&runtime);
}

const RUNTIME: &str = r#"
final class __DoriaPendingMember
{
    /**
     * The registered stream, bound by reference to its slot in the readiness
     * set. Dropping the set's members clears the slot, so it can be null.
     */
    public ?object $receiver;

    /**
     * How each callback takes and gives values, by bit: its region in fields
     * (1 prepareRead, 2 completeRead, 4 prepareWrite, 8 completeWrite) and a
     * completion's outcome in fields (16 completeRead, 32 completeWrite).
     */
    public function __construct(object &$receiver, public readonly string $getter,
        private readonly ?string $prepareRead, private readonly ?string $completeRead,
        private readonly ?string $prepareWrite, private readonly ?string $completeWrite,
        private readonly int $fields = 0)
    {
        $this->receiver = &$receiver;
    }

    public function source(): FFI\CData
    {
        $getter = $this->getter;
        return $this->receiver->$getter()->__doriaNativeReadinessSource();
    }

    /** Runs a callback that takes its region as an object, and gives its result. */
    public function dispatch(bool $preparing, bool $reading, object $request,
        __DoriaByteRegion $region): mixed
    {
        $name = $reading
            ? ($preparing ? $this->prepareRead : $this->completeRead)
            : ($preparing ? $this->prepareWrite : $this->completeWrite);
        if ($name === null) { __DoriaNativeIo::fail('protocol'); }
        return $this->receiver->$name($request, $region);
    }

    /**
     * Runs a callback over the region `$bytes`, `$start`, `$length`. A
     * callback that takes the region as an object receives `$region`, built
     * the first time one needs it. A completion returns the runtime's
     * outcome tag, 4 when it gives none, and its count in `$count`.
     */
    public function dispatchFields(bool $preparing, bool $reading, object $request, __DoriaBytes $bytes,
        int $start, int $length, ?__DoriaByteRegion &$region, mixed &$count = null): int
    {
        if ($reading) {
            $name = $preparing ? $this->prepareRead : $this->completeRead;
            $bit = $preparing ? 1 : 2;
            $result = 16;
        } else {
            $name = $preparing ? $this->prepareWrite : $this->completeWrite;
            $bit = $preparing ? 4 : 8;
            $result = 32;
        }
        if ($name === null) { __DoriaNativeIo::fail('protocol'); }
        $count = 0;
        $byteCount = null;
        if (($this->fields & $bit) !== 0) {
            if ($preparing) {
                $this->receiver->$name($request, $bytes, $start, $length);
                return 0;
            }
            $outcome = ($this->fields & $result) !== 0
                ? $this->receiver->$name($request, $bytes, $start, $length, $byteCount)
                : $this->receiver->$name($request, $bytes, $start, $length);
        } else {
            $region ??= __DoriaByteRegion::__doriaFromFields($bytes, $start, $length, $reading);
            if ($preparing) {
                $this->dispatch(true, $reading, $request, $region);
                return 0;
            }
            $outcome = ($this->fields & $result) !== 0
                ? $this->receiver->$name($request, $region, $byteCount)
                : $this->dispatch(false, $reading, $request, $region);
        }
        if ($outcome === null) { return 4; }
        // An outcome's case tags are the runtime's.
        if (($this->fields & $result) !== 0) {
            if ($outcome === 0) { $count = $byteCount; }
            return $outcome;
        }
        $tag = $outcome->__doriaMatchesCase(0) ? 0 :
            ($outcome->__doriaMatchesCase(1) ? 1 : ($outcome->__doriaMatchesCase(2) ? 2 : 3));
        if ($tag === 0) { $count = $outcome->__doriaPayloadAt(0); }
        return $tag;
    }
}

function __doria_native_opaque_storage(int $size, int $alignment): FFI\CData
{
    $runtime = __DoriaNativeIo::get();
    $word = $runtime->new('uint64_t');
    if ($size < 1 || $alignment < 1 || $alignment > FFI::alignof($word)) {
        __DoriaNativeIo::fail('layout');
    }
    return $runtime->new('uint64_t[' . intdiv($size + FFI::sizeof($word) - 1, FFI::sizeof($word)) . ']');
}

// Kind is the runtime's: 0 a write, 1 a read, 2 a watch. A watch waits on a
// source the runtime owns, so it has no member and no region.
final class __DoriaHostedOperation
{
    public function __construct(public readonly ?__DoriaPendingMember $member,
        public readonly ?__DoriaByteRegion $root, public readonly int $kind,
        public readonly __DoriaReadTransferKey|__DoriaWriteTransferKey|__DoriaWatchKey $key) {}
}

final class __DoriaHostedTransferGroup
{
    private ?FFI\CData $owner = null;
    private bool $closed = false;
    private readonly FFI $runtime;
    private readonly __DoriaHostErrors $errors;
    private readonly FFI\CData $terminal;
    private readonly FFI\CData $view;
    private readonly FFI\CData $record;
    private readonly FFI\CData $recordAddress;
    private readonly FFI\CData $caller;
    private readonly FFI\CData $length;
    private readonly FFI\CData $reading;
    private readonly FFI\CData $status;
    private readonly FFI\CData $statusAddress;
    private readonly FFI\CData $terminalAddress;
    private readonly FFI\CData $viewAddress;
    private readonly FFI\CData $outcomeAddress;
    private readonly FFI\CData $controlAddress;
    private readonly FFI\CData $callerRead;
    private readonly FFI\CData $key;
    public readonly FFI\CData $kind;
    public readonly FFI\CData $index;
    public readonly FFI\CData $outcome;
    public readonly FFI\CData $control;
    private array $requests = [];
    /** By position: the offset and length within the root of the region a transfer uses. */
    private array $windows = [];
    /** By position: the region object a callback received for the current window. */
    private array $regions = [];
    private array $operations = [];

    // Operations are indexed by plan position. A transfer contains its
    // compiler-proved member dispatch, original borrowed region and direction;
    // a watch contains only its key. The readiness set remains the sole
    // receiver owner.
    private function __construct(int $operationCount)
    {
        $this->runtime = $runtime = __DoriaNativeIo::get();
        $this->errors = new __DoriaHostErrors($operationCount);
        $layout = $runtime->new('size_t[4]');
        $runtime->dr_v1_host_adapter_error_layout(FFI::addr($layout[0]), FFI::addr($layout[1]),
            FFI::addr($layout[2]), FFI::addr($layout[3]));
        $this->terminal = __doria_native_opaque_storage($layout[2], $layout[3]);
        $runtime->dr_v1_host_pending_view_layout(FFI::addr($layout[0]), FFI::addr($layout[1]));
        $this->view = __doria_native_opaque_storage($layout[0], $layout[1]);
        // One pointer cell, rewritten for each handoff. Passing the cell reads its
        // current value without a view, and nothing keeps it past the matching reply.
        $this->record = $runtime->new('void *');
        $this->recordAddress = FFI::addr($this->record);
        $this->caller = $runtime->new('uint8_t *[1]');
        $this->length = $runtime->new('size_t[1]');
        $this->reading = $runtime->new('uint8_t[1]');
        $this->kind = $runtime->new('uint8_t[1]');
        $this->index = $runtime->new('size_t[1]');
        $this->status = $runtime->new('DrIoStatusV1');
        $this->outcome = $runtime->new('DrAdapterOutcomeV1');
        $this->control = $runtime->new('DrCompletionStatusV1');
        $this->statusAddress = FFI::addr($this->status);
        $this->terminalAddress = FFI::addr($this->terminal[0]);
        $this->viewAddress = FFI::addr($this->view[0]);
        $this->outcomeAddress = FFI::addr($this->outcome);
        $this->controlAddress = FFI::addr($this->control);
        $this->callerRead = $runtime->cast('const uint8_t **', $this->caller);
        $this->key = $runtime->new('int64_t[2]');
        foreach ([['dr_v1_transfer_adapter_outcome_layout', $this->outcome],
            ['dr_v1_transfer_outcome_layout', $this->control]] as [$query, $storage]) {
            $runtime->$query(FFI::addr($layout[0]), FFI::addr($layout[1]));
            if (FFI::sizeof($storage) !== $layout[0] || FFI::alignof($storage) !== $layout[1]) {
                __DoriaNativeIo::fail('layout');
            }
        }
    }

    public static function begin(FFI\CData $set, FFI\CData $plan, array $operations,
        array $members, mixed $deadline, mixed $cancellation): self
    {
        // Install the PHP cleanup guard before shared-core startup can dispatch.
        $consumed = false;
        try {
            $group = new self(count($operations));
            $keys = $group->planKeys($plan, $operations);
            $instant = null;
            if ($deadline !== null) {
                $instant = $group->runtime->new('DrDeadlineV1');
                $instant->low = $deadline->__doriaLowWord();
                $instant->high = $deadline->__doriaHighWord();
            }
            $state = $cancellation?->__doriaCancellationState();
            $consumed = true;
            $owner = $group->runtime->dr_v2_host_transfer_plan_configure(null, $set, $plan,
                $instant === null ? null : FFI::addr($instant), $state, $group->statusAddress);
            if ($owner === null || FFI::isNull($owner)) { $group->throwStatus(__DoriaStdIoIoOperation::Configure, $group->status); }
            $group->owner = $owner;
            foreach ($operations as $index => [$identity, $root, $kind]) {
                if ($kind === 2) {
                    // The runtime waits on a watch's source itself; the host holds only its key.
                    $group->operations[$index] = new __DoriaHostedOperation(null, null, $kind, $keys[$index]);
                    continue;
                }
                $reading = $kind === 1;
                if (!isset($members[$identity])) { __DoriaNativeIo::fail('protocol'); }
                $member = $members[$identity];
                $group->operations[$index] = new __DoriaHostedOperation($member, $root, $kind, $keys[$index]);
                $request = new __DoriaPendingRequest($group->viewAddress, $group->runtime,
                    $member, $owner);
                $group->requests[$index] = $reading
                    ? __DoriaReadRequest::__doriaFromPendingRequest($request)
                    : __DoriaWriteRequest::__doriaFromPendingRequest($request);
                // The callbacks receive the region of this window, built when
                // a callback first needs it; resubmission replaces the window.
                $group->windows[$index] = [0, count($root)];
            }
            $code = $group->drive();
            if ($code !== 0) {
                $group->closed = true; // Failed startup has already drained the whole group.
                $group->throwResult($code, __DoriaStdIoIoOperation::Configure);
            }
            return $group;
        } catch (Throwable $error) {
            if (isset($group) && __doria_cleanup_enabled()) { $group->close(); }
            throw $error;
        } finally {
            if (!$consumed && __doria_cleanup_enabled()) {
                __DoriaNativeIo::get()->dr_v1_transfer_plan_drop($plan);
            }
        }
    }

    private function native(): FFI\CData
    {
        return $this->owner ?? throw new LogicException('consumed hosted transfer group');
    }

    private function planKeys(FFI\CData $plan, array $operations): array
    {
        $runtime = $this->runtime;
        $message = $runtime->new('DrStringV1 *[1]');
        $path = $runtime->new('DrStringV1 *[1]');
        $system = $runtime->new('int64_t[1]');
        $transferred = $runtime->new('size_t[1]');
        $meta = $runtime->new('uint64_t[1]');
        $keys = [];
        foreach ($operations as $index => [, , $kind]) {
            $code = $runtime->dr_v1_checked_transfer_plan_key(null, $plan, $index, $kind,
                $this->key, $message, $path, $system, $transferred, $meta);
            try {
                if ($code === 0) {
                    $keys[] = match ($kind) {
                        0 => __DoriaWriteTransferKey::__doriaFromTransferKey($this->key[0], $this->key[1]),
                        1 => __DoriaReadTransferKey::__doriaFromTransferKey($this->key[0], $this->key[1]),
                        2 => __DoriaWatchKey::__doriaFromTransferKey($this->key[0], $this->key[1]),
                        default => __DoriaNativeIo::fail('protocol'),
                    };
                    continue;
                }
                if ($code !== 1) { __DoriaNativeIo::fail('protocol'); }
                __doria_throw_io_facts(__DoriaStdIoIoOperation::Access,
                    __DoriaStdIoIoTarget::__doriaCaseTransferPlan(),
                    __doria_native_io_reason(($meta[0] >> 16) & 255),
                    ($meta[0] & (1 << 32)) === 0 ? null : $system[0], null, 0, '');
            } finally {
                foreach ([$message, $path] as $slot) {
                    if ($slot[0] !== null && !FFI::isNull($slot[0])) { $runtime->dr_v1_string_release($slot[0]); }
                    $slot[0] = null;
                }
            }
        }
        return $keys;
    }

    public function drive(): int
    {
        $runtime = $this->runtime;
        while (true) {
            $code = $runtime->dr_v1_host_transfer_group_poll(null, $this->native(),
                $this->kind, $this->index, $this->outcomeAddress,
                $this->terminalAddress, $this->controlAddress);
            $this->errors->sweep();
            if ($code !== 8) { return $code; }
            $action = $runtime->dr_v1_host_transfer_group_action($this->native(), $this->index,
                $this->recordAddress, $this->viewAddress, $this->caller, $this->length, $this->reading);
            if ($action === 0) { continue; } // A native poll may advance without host work.
            $index = $this->index[0];
            $operation = $this->operations[$index];
            $member = $operation->member;
            // A watch is never handed to the host.
            if ($member === null) { __DoriaNativeIo::fail('protocol'); }
            $reading = $operation->kind === 1;
            // Source handoffs have no request/buffer direction yet.
            if ($action >= 3 && $reading !== ($this->reading[0] !== 0)) { __DoriaNativeIo::fail('protocol'); }
            $error = null;
            $tag = 4;
            $count = 0;
            try {
                if ($action === 1 || $action === 2) {
                    $source = $member->source();
                } else {
                    [$offset, $length] = $this->windows[$index];
                    $bytes = __DoriaByteRegion::__doriaIntoFields($operation->root, $rootStart, $rootLength);
                    $tag = $member->dispatchFields($action === 3, $reading, $this->requests[$index], $bytes,
                        $rootStart + $offset, $length, $this->regions[$index], $count);
                }
            } catch (__DoriaCheckedError $caught) {
                $this->errors->retain($index, $caught, $this->length[0], $this->terminalAddress);
                $error = $this->terminalAddress;
            }
            if ($action === 1 || $action === 2) {
                $reply = $runtime->dr_v1_host_pending_source_reply($this->record,
                    $error === null ? $source : null, $error);
            } elseif ($action === 3) {
                $reply = $runtime->dr_v1_host_pending_prepare_reply($this->viewAddress, $error);
            } elseif ($action === 4) {
                $reply = $runtime->dr_v1_host_pending_complete_reply($this->viewAddress,
                    $tag, $count, $error);
            } else { __DoriaNativeIo::fail('protocol'); }
            if ($reply !== 0) { __DoriaNativeIo::fail('protocol'); }
        }
    }

    private function throwStatus(__DoriaStdIoIoOperation $operation, FFI\CData $status): never
    {
        __doria_throw_io_facts($operation,
            __DoriaStdIoIoTarget::__doriaCaseTransferGroup(), __doria_native_io_reason($status->reason),
            $status->has_system_code === 0 ? null : $status->system_code,
            $status->has_transferred_byte_count === 0 ? null : $status->transferred_byte_count, 0, '');
    }

    public function throwResult(int $code, __DoriaStdIoIoOperation $operation): never
    {
        if ($code === 1) {
            $identity = $this->runtime->dr_v1_host_adapter_error_return($this->terminalAddress);
            throw $this->errors->take($identity);
        }
        if ($code === 3) { $this->throwStatus($operation, $this->control->transfer); }
        if ($code === 7) { $this->throwStatus(__DoriaStdIoIoOperation::Wait, $this->control->wait_failure); }
        __DoriaNativeIo::fail('protocol');
    }

    public function observe(int $kind, int $low, int $high): int
    {
        if ($this->runtime->dr_v1_host_transfer_group_observe_wait($this->native(), $kind, $low, $high,
            $this->statusAddress) !== 0) {
            $this->throwStatus(__DoriaStdIoIoOperation::Wait, $this->status);
        }
        $code = $this->drive();
        if ($code === 1 || $code === 3 || $code === 7) {
            $this->throwResult($code, __DoriaStdIoIoOperation::Configure);
        }
        return $code;
    }

    public function observeWait(int $tag, mixed $instant): int
    {
        if ($tag === 0) { return $this->observe(0, 0, 0); }
        if ($tag === 3) { return $this->observe(1, 0, 0); }
        if ($tag === 1) { $kind = 2; }
        elseif ($tag === 2) { $kind = 3; }
        else { __DoriaNativeIo::fail('protocol'); }
        return $this->observe($kind, $instant->__doriaLowWord(), $instant->__doriaHighWord());
    }

    // The poll reports the completed operation's plan position.
    public function completionKind(): int
    {
        return $this->operations[$this->index[0]]->kind;
    }

    public function observed(int $kind): __DoriaReadTransferKey|__DoriaWriteTransferKey|__DoriaWatchKey|null
    {
        $code = $this->runtime->dr_v1_host_transfer_group_observed($this->native(), $kind, $this->key);
        if ($code === 1) { return null; }
        if ($code !== 0) { __DoriaNativeIo::fail('protocol'); }
        $operation = $this->operations[$this->key[1]];
        $key = $operation->key;
        if ($operation->kind !== $kind || $key->__doriaLowWord() !== $this->key[0]
            || $key->__doriaHighWord() !== $this->key[1]) { __DoriaNativeIo::fail('protocol'); }
        return $key;
    }

    public function readRegion(__DoriaReadTransferKey $key): ?__DoriaByteRegion
    {
        $bytes = $this->readRegionFields($key, $start, $length);
        return __DoriaByteRegion::__doriaFromFields($bytes, $start, $length, false);
    }

    /** `readRegion` in the region's fields: its storage, and its start and length in `$start` and `$length`. */
    public function readRegionFields(__DoriaReadTransferKey $key, mixed &$start = null,
        mixed &$length = null): ?__DoriaBytes
    {
        $start = null;
        $length = null;
        $key->__doriaWriteNativeTransferKey($this->key);
        $code = $this->runtime->dr_v1_host_transfer_group_read_region($this->native(), $this->key,
            $this->callerRead, $this->length, $this->statusAddress);
        if ($code === 1) { return null; }
        if ($code === 3) { $this->throwStatus(__DoriaStdIoIoOperation::Access, $this->status); }
        if ($code !== 0) { __DoriaNativeIo::fail('protocol'); }
        // The core has proved this exact key's position, direction and availability.
        $index = $this->key[1];
        $bytes = __DoriaByteRegion::__doriaIntoFields($this->operations[$index]->root, $rootStart, $rootLength);
        $start = $rootStart + $this->windows[$index][0];
        $length = $this->length[0];
        return $bytes;
    }

    public function resubmit(__DoriaReadTransferKey|__DoriaWriteTransferKey $key,
        bool $reading, int $offset, int $length): void
    {
        $key->__doriaWriteNativeTransferKey($this->key);
        if ($this->runtime->dr_v1_host_transfer_group_resubmit($this->native(), $this->key,
            (int) $reading, $offset, $length, $this->statusAddress) !== 0) {
            $this->throwStatus(__DoriaStdIoIoOperation::Configure, $this->status);
        }
        // Successful core validation proves this position and its original root range.
        $index = $this->key[1];
        $this->windows[$index] = [$offset, $length];
        unset($this->regions[$index]);
        $code = $this->drive();
        if ($code !== 0) { $this->throwResult($code, __DoriaStdIoIoOperation::Configure); }
    }

    // Arming is synchronous: the runtime answers at once and no poll follows.
    public function resubmitWatch(__DoriaWatchKey $key): void
    {
        $key->__doriaWriteNativeTransferKey($this->key);
        if ($this->runtime->dr_v1_host_transfer_group_resubmit_watch($this->native(), $this->key,
            $this->statusAddress) !== 0) {
            $this->throwStatus(__DoriaStdIoIoOperation::Configure, $this->status);
        }
    }

    public function close(): void
    {
        if ($this->owner === null) { return; }
        try {
            if (!$this->closed) {
                $this->runtime->dr_v1_host_transfer_group_close($this->owner);
                $code = $this->drive();
                if ($code !== 0 || $this->kind[0] !== 3) {
                    __DoriaNativeIo::fail('protocol',
                        "draining ended with code {$code} and kind {$this->kind[0]}");
                }
                $this->closed = true;
            }
            $this->runtime->dr_v1_host_transfer_group_drop(null, $this->owner);
        } catch (Throwable $problem) {
            // Ending a group raises nothing: a transfer's error stays with
            // the transfer. Anything thrown here would leave the native group
            // half ended behind a set that believes it is still in use.
            $thrower = $problem->getTrace()[0] ?? [];
            __DoriaNativeIo::fail('protocol', get_class($problem) . " in " .
                ($thrower["class"] ?? "") . "::" . ($thrower["function"] ?? "") . ": " .
                $problem->getMessage());
        } finally {
            $this->owner = null;
            $this->errors->sweep();
            $this->regions = $this->windows = [];
            $this->requests = $this->operations = [];
        }
    }

    public function __destruct()
    {
        if (__doria_cleanup_enabled()) { $this->close(); }
    }
}
"#;

#[cfg(test)]
mod record_handoff_tests {
    #[test]
    fn a_handoff_passes_its_record_cell_without_forming_a_view() {
        assert!(!super::RUNTIME.contains("$this->record[0]"));
        assert!(super::RUNTIME.contains("dr_v1_host_pending_source_reply($this->record,"));
    }
}
