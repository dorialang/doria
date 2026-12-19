//! Program-wide PHP standard I/O uses the canonical native device coordinator.

use super::php_type_symbol;

pub(super) fn emit_runtime(output: &mut String, native: bool) {
    output.push_str(if native {
        "const __DORIA_NATIVE_STANDARD_IO = true;\n"
    } else {
        "const __DORIA_NATIVE_STANDARD_IO = false;\n"
    });
    let mut runtime = RUNTIME.to_string();
    for name in ["ReadOutcome", "WriteOutcome"] {
        runtime = runtime.replace(
            &format!("__Doria{name}"),
            &php_type_symbol(&format!("Doria\\Std\\Io\\{name}")),
        );
    }
    output.push_str(&super::streams::bind_outcomes(runtime));
}

const RUNTIME: &str = r#"
final class __DoriaNativeStandardIo
{
    private static ?self $instance = null;
    private readonly FFI $runtime;
    private array $slots;
    private array $sources = [];

    private function __construct()
    {
        $this->runtime = __DoriaNativeIo::get();
        $this->slots = [];
        foreach (['result' => 'void *[1]', 'message' => 'DrStringV1 *[1]',
            'path' => 'DrStringV1 *[1]', 'system' => 'int64_t[1]',
            'valid' => 'size_t[1]', 'invalid' => 'size_t[1]',
            'transferred' => 'size_t[1]', 'meta' => 'uint64_t[1]',
            'tag' => 'uint64_t[1]', 'count' => 'size_t[1]'] as $name => $type) {
            $this->slots[$name] = $this->runtime->new($type);
        }
    }

    public static function get(): self { return self::$instance ??= new self(); }

    public function source(int $stream, string $class): object
    {
        return $this->sources[$stream] ??= $class::__doriaFromReadinessSource(
            $this->runtime->dr_v1_standard_stream_readiness_source($stream));
    }

    private function text(?FFI\CData $value): string
    {
        if ($value === null || FFI::isNull($value)) { return ''; }
        $length = $this->runtime->dr_v1_string_length($value);
        return $length === 0 ? '' : FFI::string($this->runtime->dr_v1_string_data($value), $length);
    }

    private function releaseErrors(): void
    {
        foreach (['message', 'path'] as $name) {
            $value = $this->slots[$name][0];
            $this->slots[$name][0] = null;
            if ($value !== null && !FFI::isNull($value)) { $this->runtime->dr_v1_string_release($value); }
        }
    }

    private function failure(int $start, int $end, string $callable): never
    {
        $s = &$this->slots;
        $meta = $s['meta'][0];
        $targetTag = ($meta >> 8) & 255;
        $message = $this->text($s['message'][0]);
        $path = $this->text($s['path'][0]);
        if ((($meta >> 24) & 255) === 1) {
            $source = $targetTag === 0 ? __DoriaStdIoUtf8InputSource::File($path)
                : __DoriaStdIoUtf8InputSource::__doriaCaseStandardInput();
            __doria_throw(new __DoriaStdIoInvalidUtf8Error($message, $source, $s['valid'][0],
                ($meta & (1 << 33)) === 0 ? null : $s['invalid'][0]),
                __doria_checked_origin($start, $end), $callable);
        }
        __doria_throw(new __DoriaStdIoIoError($message, __doria_native_io_operation($meta & 255),
            __doria_native_io_target($targetTag, $path),
            __doria_native_io_reason(($meta >> 16) & 255),
            ($meta & (1 << 32)) === 0 ? null : $s['system'][0],
            ($meta & (1 << 34)) === 0 ? null : $s['transferred'][0]),
            __doria_checked_origin($start, $end), $callable);
    }

    public function transfer(int $stream, bool $reading, __DoriaByteRegion $region): mixed
    {
        $source = $region->__doriaNativeStorage($reading);
        $tag = $this->exchange($stream, $reading, $source, $region->__doriaRegionOffset(), count($region), $count);
        if ($reading) {
            return match ($tag) {
                0 => __DORIA_READ_DATA_RESULT__($count),
                1 => __DORIA_READ_BLOCK_RESULT__(),
                2 => __DORIA_READ_EOF_RESULT__(),
                default => __DoriaNativeIo::fail('protocol'),
            };
        }
        return match ($tag) {
            0 => __DORIA_WRITE_DATA_RESULT__($count),
            1 => __DORIA_WRITE_BLOCK_RESULT__(),
            default => __DoriaNativeIo::fail('protocol'),
        };
    }

    /** `transfer` with the region and the outcome in their fields: the outcome's case, and its count in `$byteCount`. */
    public function transferFields(int $stream, bool $reading, __DoriaBytes $source, int $offset, int $length,
        mixed &$byteCount = null): int
    {
        $tag = $this->exchange($stream, $reading, $source, $offset, $length, $count);
        $byteCount = $tag === 0 ? $count : null;
        if ($reading) {
            return match ($tag) {
                0 => __DORIA_READ_DATA_TAG__,
                1 => __DORIA_READ_BLOCK_TAG__,
                2 => __DORIA_READ_EOF_TAG__,
                default => __DoriaNativeIo::fail('protocol'),
            };
        }
        return match ($tag) {
            0 => __DORIA_WRITE_DATA_TAG__,
            1 => __DORIA_WRITE_BLOCK_TAG__,
            default => __DoriaNativeIo::fail('protocol'),
        };
    }

    /** One transfer: the runtime's outcome tag, and its count in `$count`. */
    private function exchange(int $stream, bool $reading, __DoriaBytes $source, int $offset, int $length,
        mixed &$count): int
    {
        $s = &$this->slots;
        $code = $this->runtime->dr_v1_host_standard_stream_io(null, $stream, $reading ? 1 : 2,
            $source->__doriaNativeBase(), count($source), $offset, $length, $s['tag'], $s['count'],
            $s['message'], $s['path'], $s['system'], $s['transferred'], $s['meta']);
        try {
            if ($code === 1) { $this->failure(0, 0, ''); }
            if ($code !== 0) { __DoriaNativeIo::fail('protocol'); }
            $tag = $s['tag'][0];
            $count = $s['count'][0];
        } finally { $this->releaseErrors(); }
        return $tag;
    }

    public function intrinsic(int $operation, ?string $path, string|__DoriaBytes|null $contents,
        int $start, int $end, string $callable): mixed
    {
        $s = &$this->slots;
        $runtime = $this->runtime;
        $nativePath = $path === null ? null : $runtime->dr_v1_string_from_utf8($path, strlen($path));
        $length = $contents instanceof __DoriaBytes ? count($contents) : strlen($contents ?? '');
        $data = $contents instanceof __DoriaBytes
            ? ($length === 0 ? null : $runtime->cast('char *', $contents->__doriaNativeBase()))
            : $contents;
        try {
            $code = $runtime->dr_v4_checked_io(null, $operation, $nativePath, $data, $length,
                $s['result'], $s['message'], $s['path'], $s['system'], $s['valid'],
                $s['invalid'], $s['transferred'], $s['meta']);
            if ($code === 1) { $this->failure($start, $end, $callable); }
            if ($code !== 0) { __DoriaNativeIo::fail('protocol'); }
            if ($operation === 2 || $operation === 3) {
                $owner = $runtime->cast('DrBytesV1 *', $s['result'][0]);
                $value = __DoriaBytes::__doriaFromNativeBytes($owner);
                $s['result'][0] = null;
                return $value;
            }
            if ($operation === 0 || $operation === 1) {
                $value = $s['result'][0];
                return $value === null || FFI::isNull($value) ? null
                    : $this->text($runtime->cast('DrStringV1 *', $value));
            }
            return null;
        } finally {
            if ($nativePath !== null) { $runtime->dr_v1_string_release($nativePath); }
            $value = $s['result'][0];
            $s['result'][0] = null;
            if ($value !== null && !FFI::isNull($value)) {
                if ($operation === 2 || $operation === 3) { $runtime->dr_v1_bytes_free($runtime->cast('DrBytesV1 *', $value)); }
                else { $runtime->dr_v1_string_release($runtime->cast('DrStringV1 *', $value)); }
            }
            $this->releaseErrors();
        }
    }
}
"#;
