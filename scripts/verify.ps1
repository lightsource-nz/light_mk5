# Checks that light_mk5 targets are signed with the expected key. Thin wrapper over
# $env:LIGHT_PATH/scripts/light-verify.ps1 -- the logic is shared, only the defaults are local.
#
# USAGE:  scripts/verify.ps1 [-Target <name>[,<name>...]] [-Preset <name>] [-Key <pem>] [-Directory <path>]
param(
        [string[]]$Target,
        [string]$Preset,
        [string]$Key,
        [string]$Directory
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
. (Join-Path $PSScriptRoot 'light-tools.ps1')

if (-not $Target) { $Target = (& (Join-Path $PSScriptRoot 'project.config.ps1')).DefaultTarget }

& (Join-Path $LightScripts 'light-verify.ps1') -Target $Target -Preset $Preset -Key $Key -Directory $Directory -ProjectRoot $root
