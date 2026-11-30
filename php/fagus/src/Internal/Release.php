<?php

declare(strict_types=1);

namespace Fagus\Internal;

/**
 * The release of the fagus binary that this package works with. `tools/pin-binaries.php` writes
 * this file when the binaries of a release are built.
 *
 * @internal
 */
final class Release
{
    /** The version of the binary. */
    public const string VERSION = '1.3.0';

    /** The GitHub repository whose releases hold the binaries. */
    public const string REPOSITORY = 'nforst/fagus';

    /**
     * The SHA-256 of the binary for each target. Empty in a development version, which has no
     * built binaries.
     *
     * @var array<string, string>
     */
    public const array BINARIES = [
        'aarch64-apple-darwin' => '968625e546caa7843df2cd962fb96220fdff9affa154f4c3ac0aab8babc42f8b',
        'aarch64-unknown-linux-gnu' => '5692455d9287bdf291ab0b8cb62f53d7d06aa108389b6d53a94b3899504b405d',
        'aarch64-unknown-linux-musl' => 'c0ddafb77b3d50f644e84e3160a143cb08a95dab2b763cddbddb141fffe98487',
        'x86_64-apple-darwin' => 'caeae0bedc1ac39f158a0e92e784c90444b686cb3f2511444398fc16dccdc52e',
        'x86_64-pc-windows-msvc' => 'fb3d3b77cd8d4cbb006d46f1b47f941dace5f1c3b1cdd79e6528d53f99e88868',
        'x86_64-unknown-freebsd' => '1841496c4e4d469a50fc806b7973288d94aa4075dfba37404cb6a5500dc917af',
        'x86_64-unknown-linux-gnu' => '8cbc0c17c9032b8080abfedc87d290a8d569a8e87228d15b7c4b780b241f34e2',
        'x86_64-unknown-linux-musl' => '9395f5d74ddd25c91f369c634ef05fd8df541c62a2dfa41a8434f1eec5b84baf',
    ];
}
