<?php
// Appended to compiler output to exercise private host-controller storage and
// dispatch alongside the public standard-device contract regressions.
final class __TestStandardReadiness
{
    public function __construct(private readonly int $stream) {}
    public function __doriaNativeReadinessSource(): FFI\CData
    {
        return __DoriaNativeIo::get()->dr_v1_standard_stream_readiness_source($this->stream);
    }
}

final class __TestPendingDispatch
{
    public ?object $request = null;
    public ?__DoriaByteRegion $region = null;

    private function accept(string $method, object $request, __DoriaByteRegion $region): string
    {
        if ($request !== $this->request || $region !== $this->region) {
            throw new LogicException('callback argument transport changed');
        }
        return $method;
    }

    public function prepareRead(object $request, __DoriaByteRegion $region): string
    { return $this->accept(__FUNCTION__, $request, $region); }
    public function completeRead(object $request, __DoriaByteRegion $region): string
    { return $this->accept(__FUNCTION__, $request, $region); }
    public function prepareWrite(object $request, __DoriaByteRegion $region): string
    { return $this->accept(__FUNCTION__, $request, $region); }
    public function completeWrite(object $request, __DoriaByteRegion $region): string
    { return $this->accept(__FUNCTION__, $request, $region); }
}

// A member dispatches each phase and direction to the stream's own method,
// with the group's request and region, and follows its slot in the set.
$probes = [new __TestPendingDispatch()];
$member = new __DoriaPendingMember($probes[0], 'unused',
    'prepareRead', 'completeRead', 'prepareWrite', 'completeWrite');
$dispatchBytes = __DoriaBytes::fromArray([1, 2], 0, 0, '');
for ($round = 0; $round < 2; ++$round) {
    if ($round === 1) { $probes[0] = new __TestPendingDispatch(); }
    $probe = $probes[0];
    $probe->request = new stdClass();
    $probe->region = $dispatchBytes->getRegion($round, 1, 0, 0, '');
    foreach ([true, false] as $reading) {
        foreach ([true, false] as $preparing) {
            $expected = ($preparing ? 'prepare' : 'complete') . ($reading ? 'Read' : 'Write');
            if ($member->dispatch($preparing, $reading, $probe->request, $probe->region) !== $expected) {
                throw new LogicException('callback phase, direction or receiver changed');
            }
        }
    }
}
unset($probes, $probe, $member, $dispatchBytes);

final class __TestStandardPending
{
    public int $getters = 0;
    public int $preparations = 0;
    public int $completions = 0;
    public mixed $original = null;
    public mixed $descriptor = null;
    public mixed $origin = null;
    public ?WeakReference $requestHome = null;
    public ?WeakReference $regionHome = null;
    private __TestStandardReadiness $readiness;

    public function __construct(public readonly int $stream, private readonly string $failure = '')
    {
        $this->readiness = new __TestStandardReadiness($stream);
    }

    public function source(): __TestStandardReadiness
    {
        ++$this->getters;
        if ($this->failure === 'getter' && $this->getters === 3) {
            try {
                __doria_throw_io_facts(__DoriaStdIoIoOperation::Read,
                    __DoriaStdIoIoTarget::__doriaCaseStandardInput(), __DoriaStdIoIoErrorReason::Other,
                    0, 0, 0, 'original getter');
            } catch (__DoriaCheckedError $caught) {
                $this->original = $caught->error();
                $this->descriptor = $caught->descriptor;
                $this->origin = $caught->origin;
                throw $caught;
            }
        }
        return $this->readiness;
    }

    // The group passes one request for the life of a transfer, and the
    // region of the current submission.
    private function accept(object $request, __DoriaByteRegion $region): __DoriaPendingRequest
    {
        if ($this->requestHome === null) { $this->requestHome = WeakReference::create($request); }
        if ($this->requestHome->get() !== $request) { throw new LogicException('callback request was rebuilt'); }
        $this->regionHome = WeakReference::create($region);
        return $request->__doriaNativePendingRequest();
    }

    public function prepare(object $request, __DoriaByteRegion $region): void
    {
        $pending = $this->accept($request, $region);
        ++$this->preparations;
        $stream = $this->failure === 'device' ? 1 : $this->stream;
        $pending->configureStandard($stream,
            $region->__doriaNativeStorage($this->stream === 0), $region->__doriaRegionOffset(), count($region));
    }

    public function complete(object $request, __DoriaByteRegion $region): mixed
    {
        $pending = $this->accept($request, $region);
        ++$this->completions;
        return $this->stream === 0 ? $pending->readOutcome() : $pending->writeOutcome();
    }
}

$runtime = __DoriaNativeIo::get();
$addressProperties = [];
$requestsProperty = new ReflectionProperty(__DoriaHostedTransferGroup::class, 'requests');
$regionsProperty = new ReflectionProperty(__DoriaHostedTransferGroup::class, 'regions');
foreach (['statusAddress', 'terminalAddress', 'viewAddress', 'outcomeAddress',
    'controlAddress', 'callerRead', 'key'] as $name) {
    $property = new ReflectionProperty(__DoriaHostedTransferGroup::class, $name);
    if (!$property->isReadOnly()) { throw new LogicException('group scratch is replaceable'); }
    $addressProperties[$name] = $property;
}
$source = file(__FILE__);
foreach (['drive', 'observe', 'observed', 'readRegion', 'resubmit', 'throwResult'] as $name) {
    $method = new ReflectionMethod(__DoriaHostedTransferGroup::class, $name);
    $body = implode('', array_slice($source, $method->getStartLine() - 1,
        $method->getEndLine() - $method->getStartLine() + 1));
    foreach (['FFI::addr(', '->new(', '->cast(', '->__doriaNativeTransferKey('] as $allocation) {
        if (str_contains($body, $allocation)) {
            throw new LogicException('group operation rebuilds native scratch: ' . $name);
        }
    }
}
$method = new ReflectionMethod(__DoriaPendingMember::class, 'dispatch');
$body = implode('', array_slice($source, $method->getStartLine() - 1,
    $method->getEndLine() - $method->getStartLine() + 1));
foreach (['$arguments', '...$'] as $allocation) {
    if (str_contains($body, $allocation)) { throw new LogicException('callback rebuilds argument storage'); }
}
$begin = static function(__TestStandardPending $device, __DoriaByteRegion $region,
    FFI\CData &$set): __DoriaHostedTransferGroup {
    $runtime = __DoriaNativeIo::get();
    $status = $runtime->new('DrIoStatusV1');
    $set = $runtime->dr_v1_readiness_set_new(null, FFI::addr($status));
    if ($set === null || FFI::isNull($set)) { throw new LogicException('set creation failed'); }
    $key = $runtime->new('uint64_t[2]');
    $reading = $device->stream === 0;
    if ($runtime->dr_v1_readiness_set_add_host_pending_source($set,
        (new __TestStandardReadiness($device->stream))->__doriaNativeReadinessSource(),
        (int) $reading, (int) !$reading, $key, FFI::addr($status)) !== 0) {
        throw new LogicException('standard registration failed');
    }
    $plan = $runtime->new('void *[1]');
    $message = $runtime->new('DrStringV1 *[1]');
    $path = $runtime->new('DrStringV1 *[1]');
    $system = $runtime->new('int64_t[1]');
    $transferred = $runtime->new('size_t[1]');
    $meta = $runtime->new('uint64_t[1]');
    $storage = $region->__doriaNativeStorage($reading);
    if ($runtime->dr_v1_host_transfer_plan_new(null, $key, $storage->__doriaNativeBase(), count($storage),
        $region->__doriaRegionOffset(), count($region), (int) $reading,
        $plan, $message, $path, $system, $transferred, $meta) !== 0) {
        throw new LogicException('standard plan creation failed');
    }
    $member = new __DoriaPendingMember($device, 'source',
        $reading ? 'prepare' : null, $reading ? 'complete' : null,
        $reading ? null : 'prepare', $reading ? null : 'complete');
    // The third element is the operation's kind: 1 a read, 0 a write.
    return __DoriaHostedTransferGroup::begin($set, $plan[0], [['device', $region, (int) $reading]],
        ['device' => $member], null, null);
};

foreach ([0, 1, 2] as $stream) {
    $bytes = __DoriaBytes::fromArray([255, 0, 81], 0, 0, 'standard pending');
    $region = $stream === 0 ? $bytes->getWritableRegion(0, 3, 0, 0, '')
        : $bytes->getRegion(0, 3, 0, 0, '');
    $device = new __TestStandardPending($stream);
    $set = $runtime->new('void *');
    $group = null;
    $requestReferences = [];
    try {
        $group = $begin($device, $region, $set);
        $addresses = [];
        foreach ($addressProperties as $name => $property) {
            $addresses[$name] = $property->getValue($group);
        }
        foreach ($requestsProperty->getValue($group) as $index => $request) {
            $requestReferences[$index] = WeakReference::create($request);
        }
        unset($request);
        if ($device->requestHome?->get() !== $requestsProperty->getValue($group)[0]) {
            throw new LogicException('callback did not receive the group request');
        }
        if ($group->observe(1, 0, 0) !== 0 || $group->outcome->tag !== 0 || $group->outcome->count !== 3 ||
            $device->getters !== 3 || $device->preparations !== 1 || $device->completions !== 1) {
            throw new LogicException('standard group changed bytes, outcome or callback count');
        }
        if ($bytes->toArray() !== [255, 0, 81]) { throw new LogicException('binary input changed'); }
        $key = $group->observed($stream === 0 ? 1 : 0);
        if ($key === null) { throw new LogicException('observed key missing'); }
        $keyWords = $runtime->new('int64_t[2]');
        $key->__doriaWriteNativeTransferKey($keyWords);
        $low = $keyWords[0];
        $high = $keyWords[1];
        $keyClass = get_class($key);
        $foreign = $keyClass::__doriaFromTransferKey(-1, PHP_INT_MIN);
        $foreign->__doriaWriteNativeTransferKey($keyWords);
        if ($keyWords[0] !== -1 || $keyWords[1] !== PHP_INT_MIN) {
            throw new LogicException('key writer changed signed identity words');
        }
        try {
            $group->resubmit($foreign, $stream === 0, 0, 0);
            throw new LogicException('foreign transfer key was accepted');
        } catch (__DoriaCheckedError) {}
        $key->__doriaWriteNativeTransferKey($keyWords);
        if ($keyWords[0] !== $low || $keyWords[1] !== $high) {
            throw new LogicException('scratch reuse retargeted a stored key');
        }
        if ($stream === 0) {
            $completed = $group->readRegion($key);
            if ($completed === null || count($completed) !== 3
                || $completed->__doriaNativeStorage(false)->get($completed->__doriaRegionOffset(), 0, 0, '') !== 255) {
                throw new LogicException('completed region changed its original storage');
            }
            unset($completed);
            $group->resubmit($key, true, 0, 3);
            if ($group->observe(1, 0, 0) !== 0 || $group->outcome->tag !== 2 || $group->outcome->count !== 0) {
                throw new LogicException('standard EOF was lost');
            }
        }
        $rounds = 1000;
        for ($round = 0; $round < $rounds; ++$round) {
            $group->resubmit($key, $stream === 0, 0, 0);
            if ($group->observe(1, 0, 0) !== 0 || $group->outcome->tag !== 0 || $group->outcome->count !== 0) {
                throw new LogicException('empty standard transfer changed its outcome');
            }
            $seen = $group->observed($stream === 0 ? 1 : 0);
            if ($seen === null || get_class($seen) !== $keyClass) {
                throw new LogicException('repeated observation lost its directional key');
            }
            $seen->__doriaWriteNativeTransferKey($keyWords);
            if ($keyWords[0] !== $low || $keyWords[1] !== $high) {
                throw new LogicException('observation changed operation identity');
            }
            if ($stream === 0) {
                $completed = $group->readRegion($seen);
                if ($completed === null || count($completed) !== 0
                    || $completed->__doriaNativeStorage(false) === null) {
                    throw new LogicException('empty completed region changed its storage');
                }
                unset($completed);
            }
            foreach ($addressProperties as $name => $property) {
                if ($property->getValue($group) !== $addresses[$name]) {
                    throw new LogicException('group rebuilt native scratch: ' . $name);
                }
            }
            foreach ($requestReferences as $index => $reference) {
                if ($reference->get() !== $requestsProperty->getValue($group)[$index]) {
                    throw new LogicException('group rebuilt its request');
                }
            }
            if ($device->regionHome?->get() !== $regionsProperty->getValue($group)[0]) {
                throw new LogicException('callback did not receive the submitted region');
            }
        }
        $attempts = ($stream === 0 ? 2 : 1) + $rounds;
        if ($device->getters !== 1 + 2 * $attempts || $device->preparations !== $attempts ||
            $device->completions !== $attempts) { throw new LogicException('request reuse changed dispatch'); }
    } finally {
        $group?->close();
        $runtime->dr_v1_readiness_set_drop(null, $set);
        $group?->close();
        foreach ($requestReferences as $reference) {
            if ($reference->get() !== null) { throw new LogicException('closed group retained a request'); }
        }
    }
}

foreach (['device', 'getter'] as $failure) {
    $bytes = __DoriaBytes::allocate(0, 0, 0, '');
    $region = $bytes->getWritableRegion(0, 0, 0, 0, '');
    $device = new __TestStandardPending(0, $failure);
    $set = $runtime->new('void *');
    try {
        $group = $begin($device, $region, $set);
        $group->close();
        throw new LogicException('invalid configuration unexpectedly succeeded');
    } catch (__DoriaCheckedError $caught) {
        $error = $caught->error();
        if ($device->getters !== 3 || $device->preparations !== 1 || $device->completions !== 0) {
            throw new LogicException('failed preparation acquired a completion obligation');
        }
        if ($failure === 'getter') {
            if ($error !== $device->original ||
                $caught->descriptor !== $device->descriptor || $caught->origin !== $device->origin ||
                $error->systemCode !== 0 || $error->transferredByteCount !== 0) {
                throw new LogicException('fresh getter Error identity or metadata changed');
            }
        } elseif ($error->operation !== __DoriaStdIoIoOperation::Configure ||
            !$error->target->__doriaMatchesCase(2) || $error->reason !== __DoriaStdIoIoErrorReason::InvalidInput ||
            $error->systemCode !== null || $error->transferredByteCount !== null) {
            throw new LogicException('standard configuration Error changed its target or fields');
        }
        $caught->dropError();
        unset($caught);
        if ($device->requestHome === null || $device->regionHome === null
            || $device->requestHome->get() !== null || $device->regionHome->get() !== null) {
            throw new LogicException('failed startup retained its request or region');
        }
    } finally {
        $runtime->dr_v1_readiness_set_drop(null, $set);
    }
}
