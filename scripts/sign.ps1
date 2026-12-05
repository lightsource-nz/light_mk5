# Builds a light_mk5 target signed with the production key from 1Password. Thin wrapper over
# $env:LIGHT_PATH/scripts/light-sign.ps1 -- the logic is shared, only the defaults are local.
#
# USAGE:  scripts/sign.ps1 [-Target <name>] [-Preset <name>] [-KeyRef op://<vault>/<item>/<field>] [-AllowDirty]
param(
        [string]$Target,
        [string]$Preset,
        [string]$KeyRef,
        [switch]$AllowDirty
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
. (Join-Path $PSScriptRoot 'light-tools.ps1')

if (-not $Target) { $Target = (& (Join-Path $PSScriptRoot 'project.config.ps1')).DefaultTarget }

& (Join-Path $LightScripts 'light-sign.ps1') -Target $Target -Preset $Preset -KeyRef $KeyRef -AllowDirty:$AllowDirty -ProjectRoot $root
