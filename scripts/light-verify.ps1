# Checks that built images are signed, and signed with the key they should be.
#
# WHY THIS EXISTS: every build signs (cmake/LightSecure.cmake), but a signature nothing checks is
# one that can quietly stop being made, or be made with the wrong key, and the first to notice is a
# board that refuses to boot. The boot ROM's own check is the one that matters; this is the same
# check made before an image leaves the build, offline, from the files.
#
# For each target, in the tree its preset owns -- or, with -Directory, in a directory of images
# copied out of it, such as the build-signed/<target>/ light-sign.ps1 leaves:
#
#   1. every signature in its .elf and .uf2 reads as verified (picotool checks it against the
#      image's own bytes and the public key the image carries);
#   2. that public key is the expected one -- a signature that verifies proves only that SOME key
#      signed the image;
#   3. the key hash the build wrote for the board's OTP (<target>.otp.json, bootkey0) is that key's,
#      so a board fused from that file accepts the image;
#   4. a copy of the .uf2 with one byte changed reads as NOT verified. picotool exits 0 either way
#      and only says so in its output, so this proves the check above can fail at all.
#
#   THE KEY defaults to the project's development key (<project>/keys/dev.pem), which is the
# framework's own for a project that keeps none: a project that ships separately signs with its own
# (LIGHT_SIGNING_KEY). -Key takes any PEM holding the public half -- an EC private key as openssl
# writes it, or a public key. A production-signed image is checked against the production key's
# public half, which is not secret and can live in the repository.
#
#   THE TREE IS NEEDED EITHER WAY: its picotool is the one that reads the images.
#
# USAGE:  light-verify.ps1 -Target <name>[,<name>...] [-Preset <name>] [-Key <pem>] [-Directory <path>]
#                          [-ProjectRoot <path>]
param(
        [Parameter(Mandatory)] [string[]]$Target,
        [string]$Preset,
        [string]$Key,
        [string]$Directory,
        [string]$ProjectRoot
)

$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot 'lib/LightProject.psm1') -Force
Import-Module (Join-Path $PSScriptRoot 'lib/LightImage.psm1')
. (Join-Path $PSScriptRoot 'light-env.ps1') -Quiet

$config = Get-LightProjectConfig -ProjectRoot ($ProjectRoot ? $ProjectRoot : (Get-LightProjectRoot))
if (-not $Key) {
        $Key = Join-Path $config.Root 'keys/dev.pem'
        if (-not (Test-Path $Key)) { $Key = Join-Path $PSScriptRoot '../keys/dev.pem' }
}
if (-not (Test-Path $Key)) { throw "no key at '$Key'" }

#   The public key in a PEM, as the 64 bytes X||Y an image carries.
#
#   Read out of the DER by hand: the curve the boot ROM verifies (secp256k1) is one the platform's
# own crypto does not load everywhere, and the public key is the one field needed. Both forms put
# it in a BIT STRING of 66 bytes -- no unused bits, then 0x04 for an uncompressed point.
function Get-PemPublicKey([string]$Path) {
        $lines = Get-Content $Path
        $der = [Convert]::FromBase64String((($lines | Where-Object { $_ -notmatch '^-----' }) -join ''))
        for ($i = 0; $i -le $der.Length - 68; $i++) {
                if ($der[$i] -eq 0x03 -and $der[$i + 1] -eq 0x42 -and $der[$i + 2] -eq 0x00 -and $der[$i + 3] -eq 0x04) {
                        return [byte[]]$der[($i + 4)..($i + 67)]
                }
        }
        throw "'$Path' holds no uncompressed EC public key -- a private key written without its public half (PKCS#8, or openssl -noout -no_public) cannot be checked against; pass its public key instead"
}

#   Every block's signature and public key, as picotool reports them.
function Get-ImageSignatures([string]$Picotool, [string]$Image) {
        $out = & $Picotool info -m $Image 2>&1
        if ($LASTEXITCODE -ne 0) { throw "picotool could not read '$Image': $($out -join "`n")" }
        $sigs = @()
        $current = $null
        foreach ($line in $out) {
                if ($line -match '^\s*signature:\s*(\S+)') {
                        $current = [pscustomobject]@{ Result = $Matches[1]; PublicKey = $null }
                        $sigs += $current
                } elseif ($line -match '^\s*public key:\s*([0-9A-Fa-f]+)' -and $current) {
                        $current.PublicKey = $Matches[1].ToUpperInvariant()
                }
        }
        return $sigs
}

#   the first target's preset; the targets of one call share a tree
if (-not $Preset) { $Preset = Resolve-LightTargetPreset -Config $config -Target $Target[0] }
$tree = Resolve-LightTree -Config $config -Preset $Preset
$cache = Join-Path $tree 'CMakeCache.txt'
if (-not (Test-Path $cache)) { throw "'$tree' is not configured -- build the targets first" }
$platform = (Select-String -Path $cache -Pattern '^PICO_PLATFORM:[A-Z]+=(.*)$' | Select-Object -First 1)?.Matches[0].Groups[1].Value
if (-not $platform) { throw "'$tree' is not a Pico SDK tree: its images are not signed, so there is nothing to verify" }
if ($platform -match '^rp2040') { throw "'$tree' builds for the RP2040, whose boot ROM verifies nothing, so its images are not signed" }

$picotool = Find-LightPicotool -Tree $tree
if (-not $picotool) { throw "no picotool in '$tree' -- build the targets first; the tree builds its own" }

if ($Directory) {
        if (-not (Test-Path $Directory -PathType Container)) { throw "no directory at '$Directory'" }
        $images = (Resolve-Path $Directory).Path
} else {
        $images = Join-Path $tree 'module'
}

$expected = Get-PemPublicKey $Key
$expectedHex = [Convert]::ToHexString($expected)
$expectedHash = [System.Security.Cryptography.SHA256]::HashData($expected)
Write-Host "expecting the key in $((Resolve-Path $Key).Path)"
Write-Host "  public key $expectedHex"

$scratch = Join-Path ([System.IO.Path]::GetTempPath()) "light-verify-$PID"
New-Item -ItemType Directory -Force $scratch | Out-Null
$failures = @()
try {
        foreach ($t in $Target) {
                $files = Get-ChildItem -Path $images -Recurse -File -Include "$t.elf", "$t.uf2", "$t.otp.json"
                $elf = $files | Where-Object Name -eq "$t.elf" | Select-Object -First 1
                $uf2 = $files | Where-Object Name -eq "$t.uf2" | Select-Object -First 1
                $otp = $files | Where-Object Name -eq "$t.otp.json" | Select-Object -First 1
                if (-not $elf -or -not $uf2) { $failures += "${t}: no .elf and .uf2 under '$images' -- build it first"; continue }

                # 1 and 2
                $unsigned = $false
                foreach ($image in $elf, $uf2) {
                        $sigs = @(Get-ImageSignatures $picotool $image.FullName)
                        if (-not $sigs) { $failures += "$($image.Name): not signed"; $unsigned = $true; continue }
                        foreach ($s in $sigs) {
                                if ($s.Result -ne 'verified') { $failures += "$($image.Name): signature $($s.Result)" }
                                elseif ($s.PublicKey -ne $expectedHex) { $failures += "$($image.Name): signed with another key ($($s.PublicKey))" }
                        }
                }

                # 3
                if (-not $otp) {
                        $failures += "${t}: no $t.otp.json -- the build wrote no key hash for the board's OTP"
                } else {
                        $bootkey = [byte[]]((Get-Content $otp.FullName -Raw | ConvertFrom-Json).bootkey0)
                        if ([Convert]::ToHexString($bootkey) -ne [Convert]::ToHexString($expectedHash)) {
                                $failures += "$($otp.Name): bootkey0 is not the expected key's hash -- a board fused from it would refuse the image"
                        }
                }

                # 4: one byte of the payload in the middle of the image, well inside what is signed
                if ($unsigned) { continue }
                $bytes = [System.IO.File]::ReadAllBytes($uf2.FullName)
                $block = [int][Math]::Floor($bytes.Length / 512 / 2)
                $bytes[$block * 512 + 32 + 100] = $bytes[$block * 512 + 32 + 100] -bxor 0xff
                $tampered = Join-Path $scratch "$t-tampered.uf2"
                [System.IO.File]::WriteAllBytes($tampered, $bytes)
                $sigs = @(Get-ImageSignatures $picotool $tampered)
                if (-not ($sigs | Where-Object Result -ne 'verified')) {
                        $failures += "${t}: a copy with one byte changed still reads as verified -- this check cannot tell a good signature from a bad one"
                }

                if (-not ($failures | Where-Object { $_ -like "$t*" })) {
                        Write-Host "  $t`: signed with the expected key, OTP hash matches, a changed copy is refused"
                }
        }
} finally {
        Remove-Item -Recurse -Force $scratch -ErrorAction SilentlyContinue
}

if ($failures) {
        $failures | ForEach-Object { Write-Host "  FAILED $_" }
        throw "$($failures.Count) signing check(s) failed in '$images'"
}
