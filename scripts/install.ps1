param(
    [string]$InstallDir = $(if ($env:HSTN_INSTALL_DIR) { $env:HSTN_INSTALL_DIR } else { Join-Path $env:USERPROFILE ".local\bin" }),
    [string]$Toolchain = $(if ($env:HSTN_NIGHTLY_TOOLCHAIN) { $env:HSTN_NIGHTLY_TOOLCHAIN } else { "nightly" })
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

function Invoke-Checked {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [string[]]$Arguments = @()
    )
    & $FilePath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "Command failed with exit code ${LASTEXITCODE}: $FilePath $($Arguments -join ' ')"
    }
}

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if (-not (Get-Command rustup -ErrorAction SilentlyContinue)) {
    throw "hstn install: rustup is required to build compiler/hstn-rustc"
}

$NightlyRustcRaw = (& rustup which --toolchain $Toolchain rustc 2>$null)
if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($NightlyRustcRaw)) {
    throw "hstn install: toolchain '$Toolchain' not found. Run: rustup toolchain install $Toolchain --component rustc-dev llvm-tools-preview"
}
$NightlyRustc = $NightlyRustcRaw.Trim()
if (-not (Test-Path $NightlyRustc)) {
    throw "hstn install: resolved rustc path does not exist: $NightlyRustc"
}
$NightlyCargo = Join-Path (Split-Path -Parent $NightlyRustc) "cargo.exe"
if (-not (Test-Path $NightlyCargo)) {
    throw "hstn install: cargo.exe not found next to $NightlyRustc"
}

$DriverTarget = if ($env:HSTN_DRIVER_TARGET_DIR) { $env:HSTN_DRIVER_TARGET_DIR } else { Join-Path $RepoRoot "target\hstn-driver" }
$WorkspaceTarget = Join-Path $RepoRoot "target"

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

$SavedWrapper = $env:RUSTC_WRAPPER
$SavedWsWrapper = $env:RUSTC_WORKSPACE_WRAPPER
$SavedBuildWrapper = $env:CARGO_BUILD_RUSTC_WRAPPER
$SavedBuildWsWrapper = $env:CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER
$SavedRustc = $env:RUSTC
$SavedBuildRustc = $env:CARGO_BUILD_RUSTC

try {
    $env:RUSTC_WRAPPER = ""
    $env:RUSTC_WORKSPACE_WRAPPER = ""
    $env:CARGO_BUILD_RUSTC_WRAPPER = ""
    $env:CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER = ""
    Remove-Item Env:RUSTC -ErrorAction SilentlyContinue
    Remove-Item Env:CARGO_BUILD_RUSTC -ErrorAction SilentlyContinue

    Push-Location $RepoRoot
    try {
        Invoke-Checked "cargo" @("build", "--release", "--locked", "-p", "hstn", "--target-dir", $WorkspaceTarget)

        $env:RUSTC = $NightlyRustc
        $env:CARGO_BUILD_RUSTC = $NightlyRustc
        Invoke-Checked $NightlyCargo @(
            "build",
            "--release",
            "--locked",
            "--bins",
            "--manifest-path", (Join-Path $RepoRoot "compiler\hstn-rustc\Cargo.toml"),
            "--target-dir", $DriverTarget
        )
    } finally {
        Pop-Location
    }
} finally {
    if ($null -eq $SavedWrapper) { Remove-Item Env:RUSTC_WRAPPER -ErrorAction SilentlyContinue } else { $env:RUSTC_WRAPPER = $SavedWrapper }
    if ($null -eq $SavedWsWrapper) { Remove-Item Env:RUSTC_WORKSPACE_WRAPPER -ErrorAction SilentlyContinue } else { $env:RUSTC_WORKSPACE_WRAPPER = $SavedWsWrapper }
    if ($null -eq $SavedBuildWrapper) { Remove-Item Env:CARGO_BUILD_RUSTC_WRAPPER -ErrorAction SilentlyContinue } else { $env:CARGO_BUILD_RUSTC_WRAPPER = $SavedBuildWrapper }
    if ($null -eq $SavedBuildWsWrapper) { Remove-Item Env:CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER -ErrorAction SilentlyContinue } else { $env:CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER = $SavedBuildWsWrapper }
    if ($null -eq $SavedRustc) { Remove-Item Env:RUSTC -ErrorAction SilentlyContinue } else { $env:RUSTC = $SavedRustc }
    if ($null -eq $SavedBuildRustc) { Remove-Item Env:CARGO_BUILD_RUSTC -ErrorAction SilentlyContinue } else { $env:CARGO_BUILD_RUSTC = $SavedBuildRustc }
}

$StageDir = Join-Path $InstallDir ".hstn-install-stage-$PID"
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null
try {
    Copy-Item -Force (Join-Path $WorkspaceTarget "release\hstn.exe") (Join-Path $StageDir "hstn.exe")
    Copy-Item -Force (Join-Path $DriverTarget "release\hstn-rustc.exe") (Join-Path $StageDir "hstn-rustc.exe")
    Copy-Item -Force (Join-Path $DriverTarget "release\hstn-rustc-driver.exe") (Join-Path $StageDir "hstn-rustc-driver.exe")

    Invoke-Checked (Join-Path $StageDir "hstn-rustc.exe") @("-vV")

    foreach ($Bin in @("hstn.exe", "hstn-rustc.exe", "hstn-rustc-driver.exe")) {
        Move-Item -Force (Join-Path $StageDir $Bin) (Join-Path $InstallDir $Bin)
    }
} finally {
    Remove-Item -Recurse -Force $StageDir -ErrorAction SilentlyContinue
}

Write-Host "Installed Houston (hstn) binaries to ${InstallDir}:"
Write-Host "  $(Join-Path $InstallDir 'hstn.exe')"
Write-Host "  $(Join-Path $InstallDir 'hstn-rustc.exe')"
Write-Host "  $(Join-Path $InstallDir 'hstn-rustc-driver.exe')"
Invoke-Checked (Join-Path $InstallDir "hstn.exe") @("doctor")
Write-Host "Ensure '$InstallDir' is on your PATH."
