#!/usr/bin/env php
<?php

declare(strict_types=1);

/**
 * Runs every guard script: each `check_*.php` and `test_*.php` in this
 * directory. CI and the local vet both call this file, so a new guard runs in
 * both as soon as it exists.
 *
 * Usage: php scripts/run_guards.php
 */

/** Scripts that match the pattern and are tools, with the reason. */
const GUARD_EXCEPTIONS = [
    'check_cargo_target_size.php' => 'reports the size of a developer\'s Cargo target',
];

/** @return list<string> */
function guard_scripts(string $directory): array
{
    $scripts = array_map('basename', [
        ...(glob($directory . '/check_*.php') ?: []),
        ...(glob($directory . '/test_*.php') ?: []),
    ]);
    return array_values(array_diff($scripts, array_keys(GUARD_EXCEPTIONS)));
}

if (realpath($_SERVER['SCRIPT_FILENAME'] ?? '') === __FILE__) {
    if ($argc !== 1) {
        fwrite(STDERR, "Usage: php scripts/run_guards.php\n");
        exit(2);
    }
    $scripts = guard_scripts(__DIR__);
    $failed = [];
    foreach ($scripts as $script) {
        $process = proc_open([PHP_BINARY, __DIR__ . '/' . $script], [STDIN, STDOUT, STDERR], $pipes, dirname(__DIR__));
        if ($process === false || proc_close($process) !== 0) {
            $failed[] = $script;
        }
    }
    if ($failed !== []) {
        fwrite(STDERR, "\nFailed guards:\n");
        foreach ($failed as $script) {
            fwrite(STDERR, "- php scripts/{$script}\n");
        }
        exit(1);
    }
    fwrite(STDOUT, count($scripts) . " guards passed\n");
}
