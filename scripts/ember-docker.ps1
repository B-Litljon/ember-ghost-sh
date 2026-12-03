<#
.SYNOPSIS
    Run ember-ghost-sh inside Docker Desktop on Windows PowerShell.
.DESCRIPTION
    Mounts your Windows user Home directory ($HOME -> /home/ember) by default so
    5-deep Auto Directory Scout and file tools work against your real folders inside
    a Linux bash container. Use -WorkdirOnly to restrict the mount to the current folder.
.EXAMPLE
    $env:META_API_KEY = "your_key"
    .\scripts\ember-docker.ps1 --watch
.EXAMPLE
    .\scripts\ember-docker.ps1 stage
.EXAMPLE
    .\scripts\ember-docker.ps1 --local --api-url http://host.docker.internal:11434
#>
[CmdletBinding(PositionalBinding = $false)]
param(
    [switch]$Build,
    [switch]$WorkdirOnly,
    [string]$Image = "",
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$PassArgs
)

$ErrorActionPreference = "Stop"

if (-not (Get-Command docker -ErrorAction SilentlyContinue)) {
    Write-Error "docker was not found on PATH. Install Docker Desktop for Windows first."
    exit 1
}

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RepoDir = Split-Path -Parent $ScriptDir
$DefaultImage = "ghcr.io/b-litljon/ember-ghost-sh:latest"
$LocalImage = "ember-ghost-sh:local"
$StateVolume = "ember-ghost-state"

$TargetImage = $Image
if ([string]::IsNullOrWhiteSpace($TargetImage)) {
    if ($Build) {
        & docker build -t $LocalImage $RepoDir
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        $TargetImage = $LocalImage
    } else {
        & docker image inspect $LocalImage *> $null
        if ($LASTEXITCODE -eq 0) {
            $TargetImage = $LocalImage
        } else {
            & docker image inspect $DefaultImage *> $null
            if ($LASTEXITCODE -eq 0) {
                $TargetImage = $DefaultImage
            } else {
                & docker pull $DefaultImage
                if ($LASTEXITCODE -eq 0) {
                    $TargetImage = $DefaultImage
                } elseif (Test-Path (Join-Path $RepoDir "Dockerfile")) {
                    Write-Host "Could not pull $DefaultImage; building $LocalImage locally..." -ForegroundColor Yellow
                    & docker build -t $LocalImage $RepoDir
                    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
                    $TargetImage = $LocalImage
                } else {
                    Write-Error "Could not pull $DefaultImage and no local Dockerfile was found."
                    exit 1
                }
            }
        }
    }
}

$DockerArgs = @(
    "run", "--rm", "-it",
    "--add-host=host.docker.internal:host-gateway",
    "-v", "${StateVolume}:/ember-state"
)

$CurrentPath = (Get-Location).Path
$HostHome = $HOME

if ($WorkdirOnly) {
    $DockerArgs += @("-v", "${CurrentPath}:/home/ember/workspace", "-w", "/home/ember/workspace")
} else {
    $DockerArgs += @("-v", "${HostHome}:/home/ember")
    $NormHome = $HostHome.TrimEnd('\', '/')
    $NormCur = $CurrentPath.TrimEnd('\', '/')
    if ($NormCur.Equals($NormHome, [System.StringComparison]::OrdinalIgnoreCase)) {
        $DockerArgs += @("-w", "/home/ember")
    } elseif ($NormCur.StartsWith($NormHome + "\", [System.StringComparison]::OrdinalIgnoreCase) -or
              $NormCur.StartsWith($NormHome + "/", [System.StringComparison]::OrdinalIgnoreCase)) {
        $Rel = $NormCur.Substring($NormHome.Length + 1).Replace('\', '/')
        $DockerArgs += @("-w", "/home/ember/$Rel")
    } else {
        $DockerArgs += @("-v", "${CurrentPath}:/home/ember/workspace", "-w", "/home/ember/workspace")
    }
}

$ForwardVars = @(
    "EMBER_API_KEY",
    "MODEL_API_KEY",
    "META_API_KEY",
    "HF_TOKEN",
    "HUGGINGFACE_HUB_TOKEN",
    "OPENAI_API_KEY",
    "EMBER_PROVIDER",
    "EMBER_MODEL",
    "EMBER_API_URL",
    "EMBER_BUDGET_CAP_USD",
    "EMBER_DEBOUNCE_MS",
    "EMBER_SCOUT_DEPTH",
    "EMBER_SCOUT_UP",
    "EMBER_SCOUT_HOME",
    "EMBER_ENABLE_THINKING",
    "EMBER_REASONING_EFFORT",
    "EMBER_LOCAL"
)

foreach ($VarName in $ForwardVars) {
    $Val = [Environment]::GetEnvironmentVariable($VarName)
    if (-not [string]::IsNullOrEmpty($Val)) {
        $DockerArgs += @("-e", $VarName)
    }
}

$DockerArgs += $TargetImage
if ($PassArgs) {
    $DockerArgs += $PassArgs
}

& docker @DockerArgs
exit $LASTEXITCODE
