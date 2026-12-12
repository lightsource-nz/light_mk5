# Builds a target signed with the production key, fetched from 1Password for the length of the
# build and never written anywhere.
#
# WHY THIS EXISTS: every build signs, with the development key (cmake/LightSecure.cmake), so the
# signing path is exercised every day. What differs at release is only the key -- and a production
# key in a file is a production key in every backup, sync and stray copy of that file. So it
# stays in the vault, and this script is the one way it reaches a build:
#
#   1. the target is built as usual first, so a broken tree fails before the vault is touched;
#   2. the key is read from 1Password (`op read`) into one fixed in-memory buffer;
#   3. it is served on a named pipe of a fresh random name, to this tree's picotool and nothing
#      else (scripts/lib/LightSigningKey.psm1), while the tree is reconfigured to sign from that
#      pipe (LIGHT_SIGNING_KEY_SERVED) and the target and its bootloader are built again;
#   4. the signed images are copied out to build-signed/<target>/, each with the <name>.otp.json
#      that fuses a board with the production key's hash, and then -- whatever happened --
#      the pipe is closed, the buffer zeroed, and the tree put back to signing with the
#      development key, so the next ordinary build re-seals its images with that.
#
#   A DEVICE ACCEPTS ONLY THE KEY WHOSE HASH IS IN ITS OTP. A board provisioned with the
# development key will refuse what this produces, and the other way round. Check the output with
# light-verify.ps1 -Directory build-signed/<target> -Key <the production public key>.
#
# USAGE:  light-sign.ps1 [-Target <name>] [-Preset <name>] [-KeyRef op://<vault>/<item>/<field>]
#                        [-AllowDirty] [-ProjectRoot <path>]
#
#   -KeyRef defaults to the project's Signing.KeyRef (scripts/project.config.ps1).
param(
        [string]$Target,
        [string]$Preset,
        [string]$KeyRef,
        [switch]$AllowDirty,
        [string]$ProjectRoot
)

$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot 'lib/LightProject.psm1') -Force
Import-Module (Join-Path $PSScriptRoot 'lib/LightSigningKey.psm1') -Force
. (Join-Path $PSScriptRoot 'light-env.ps1') -Quiet

$config = Get-LightProjectConfig -ProjectRoot ($ProjectRoot ? $ProjectRoot : (Get-LightProjectRoot))
if (-not $Target) { $Target = Resolve-LightDefaultTarget -Config $config }
if (-not $Preset) { $Preset = Resolve-LightTargetPreset -Config $config -Target $Target }
$tree = Resolve-LightTree -Config $config -Preset $Preset
$targetConfig = $config.Targets[$Target]
$bootloader = if ($targetConfig) { $targetConfig.Bootloader } else { $null }

if (-not $KeyRef) { $KeyRef = $config.Signing.KeyRef }
if (-not $KeyRef) {
        throw "no signing key reference: pass -KeyRef op://<vault>/<item>/<field>, or set Signing = @{ KeyRef = '...' } in the project's scripts/project.config.ps1"
}
if ($KeyRef -notmatch '^op://') { throw "-KeyRef must be a 1Password secret reference (op://<vault>/<item>/<field>), not '$KeyRef'" }

#   a signed image should be one anyone can rebuild from the repository: the version it is stamped
# with is derived from git, and a dirty tree's describes nothing that exists anywhere else
if (-not $AllowDirty -and (git -C $config.Root status --porcelain)) {
        throw "working tree is dirty -- a signed image must come from a committed state. Commit first, or pass -AllowDirty if you know why you want this."
}

$build = Join-Path $PSScriptRoot 'light-build.ps1'
$targets = @($Target) + @($bootloader | Where-Object { $_ })

#   1. an ordinary build first: configures the tree if need be, builds the picotool that will be
# given the key, and fails here -- before the vault is asked -- if anything is broken
foreach ($t in $targets) { & $build -Target $t -Preset $Preset -ProjectRoot $config.Root }

$picotool = Join-Path $tree "_deps/picotool/picotool$(if ($IsWindows) { '.exe' })"
if (-not (Test-Path $picotool)) { throw "no picotool at '$picotool' after building: the tree's post-processing did not build one" }
$picotool = (Resolve-Path $picotool).Path

$out = Join-Path $config.Root "build-signed/$Target"
$key = $null
$server = $null
$served = $false
try {
        #   2. the key, into one buffer
        Write-Host "reading the signing key from 1Password ($KeyRef)"
        $key = Read-LightSigningKey -Reference $KeyRef

        #   3. served to this tree's picotool, while the tree signs from the pipe
        $server = [Light.KeyServer]::new($key.Buffer, $key.Length, $picotool)
        Write-Host "serving the key to $picotool"
        #   marked before the attempt: a configure that fails part-way has still written the cache
        $served = $true
        cmake -B $tree "-DLIGHT_SIGNING_KEY_SERVED=$($server.Path)" | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "reconfiguring '$tree' to sign from the served key failed (exit $LASTEXITCODE)" }
        #   one at a time, so no two seals ask for the key at once (the server has spare listeners
        # regardless)
        foreach ($t in $targets) { & $build -Target $t -Preset $Preset -ProjectRoot $config.Root }

        $refused = @($server.Refused)
        if ($server.Served -lt $targets.Count) {
                throw "picotool was given the key $($server.Served) time(s) for $($targets.Count) image(s): something was not re-sealed, so what is in the tree may still carry the development signature"
        }

        #   4. out of the tree before it goes back to the development key
        New-Item -ItemType Directory -Force $out | Out-Null
        foreach ($t in $targets) {
                $found = Get-ChildItem -Path $tree -Recurse -File -Include "$t.elf", "$t.bin", "$t.uf2", "$t.otp.json" |
                        Where-Object { $_.FullName -notmatch '[\\/]_deps[\\/]' }
                if (-not $found) { throw "no images for '$t' under '$tree'" }
                $found | Copy-Item -Destination $out -Force
        }
        Write-Host "signed: $($targets -join ', ') -> $out ($($server.Served) seal(s) from the served key)"
        if ($refused) {
                Write-Warning "the key pipe turned away $($refused.Count) connection(s) from other programs, given nothing: $(($refused | Sort-Object -Unique) -join ', ')"
        }
} finally {
        if ($server) { $server.Dispose() }
        if ($key) { [Light.SigningKey]::Clear($key.Buffer) }
        if ($served) {
                #   back to the development key: the next ordinary build re-seals with it, since the
                # seal command changes back
                cmake -B $tree "-DLIGHT_SIGNING_KEY_SERVED=" | Out-Null
                if ($LASTEXITCODE -ne 0) {
                        Write-Warning "could not put '$tree' back to the development key -- reconfigure it with: cmake -B $tree -DLIGHT_SIGNING_KEY_SERVED="
                }
        }
}
