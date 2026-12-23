[CmdletBinding()]
Param(
    [Parameter()][Alias('i')][switch]$Install,
    [Parameter()][Alias('h')][switch]$Help,
    [Parameter()][Alias('a')][string]$Architecture,
    [Parameter()][string]$Name
)

. "$PSScriptRoot/lib/workspace.ps1"

# https://stackoverflow.com/questions/57949031/powershell-script-stops-if-program-fails-like-bash-set-o-errexit
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$buildSuccess = $false
$canCodeSign = $false

$OSArchitecture = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    "X64" { "x86_64" }
    "Arm64" { "aarch64" }
    default { throw "Unsupported architecture" }
}

$Architecture = if ($Architecture) {
    $Architecture
} else {
    $OSArchitecture
}

$CargoOutDir = "./target/$Architecture-pc-windows-msvc/release"

function Get-VSArch {
    param(
        [string]$Arch
    )

    switch ($Arch) {
        "x86_64" { "amd64" }
        "aarch64" { "arm64" }
    }
}

$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$component = if ($Architecture -eq "aarch64") { "ARM64" } else { "x86.x64" }
$installation = & $vswhere -latest -products '*' -requires "Microsoft.VisualStudio.Component.VC.Tools.$component" -property installationPath
if (-not $installation) {
    throw "Visual Studio C++ tools for $Architecture are required"
}
$innoSetupPath = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
if (-not (Test-Path $innoSetupPath)) {
    throw "Missing Inno Setup compiler: $innoSetupPath"
}

Push-Location
& "$installation\Common7\Tools\Launch-VsDevShell.ps1" -Arch (Get-VSArch -Arch $Architecture) -HostArch (Get-VSArch -Arch $OSArchitecture)
Pop-Location

$target = "$Architecture-pc-windows-msvc"

if ($Help) {
    Write-Output "Usage: test.ps1 [-Install] [-Help]"
    Write-Output "Build the installer for Windows.\n"
    Write-Output "Options:"
    Write-Output "  -Architecture, -a Which architecture to build (x86_64 or aarch64)"
    Write-Output "  -Install, -i      Run the installer after building."
    Write-Output "  -Help, -h         Show this help message."
    exit 0
}

Push-Location -Path crates/zed
$channel = Get-Content "RELEASE_CHANNEL"
$appIconName = if ($channel -eq "stable") { "app-icon" } else { "app-icon-$channel" }
$env:ZED_RELEASE_CHANNEL = $channel
$env:RELEASE_CHANNEL = $channel
Pop-Location

function CheckEnvironmentVariables {
    if(-not $env:CI) {
        return
    }

    $requiredVars = @('ZED_WORKSPACE', 'RELEASE_VERSION', 'ZED_RELEASE_CHANNEL')

    foreach ($var in $requiredVars) {
        if ([string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable($var))) {
            Write-Error "$var is not set"
            exit 1
        }
    }

    # On PRs from forks the signing secrets are not populated,
    # so skip code signing instead of failing, like bundle-mac does.
    $signingVars = @(
        'AZURE_TENANT_ID', 'AZURE_CLIENT_ID', 'AZURE_CLIENT_SECRET',
        'ACCOUNT_NAME', 'CERT_PROFILE_NAME', 'ENDPOINT',
        'FILE_DIGEST', 'TIMESTAMP_DIGEST', 'TIMESTAMP_SERVER'
    )

    $missingVars = @($signingVars | Where-Object { [string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable($_)) })
    if ($missingVars.Count -eq 0) {
        $script:canCodeSign = $true
    } else {
        Write-Host "====== WARNING ======"
        Write-Host "One or more of the following variables are missing: $($missingVars -join ', ')"
        Write-Host "This bundle will not be code signed"
        Write-Host "====== WARNING ======"
    }
}

function PrepareForBundle {
    if (Test-Path "$innoDir") {
        Remove-Item -Path "$innoDir" -Recurse -Force
    }
    New-Item -Path "$innoDir" -ItemType Directory -Force
    Copy-Item -Path "$env:ZED_WORKSPACE\crates\zed\resources\windows\*" -Destination "$innoDir" -Recurse -Force
    $license = [System.IO.File]::ReadAllText("$env:ZED_WORKSPACE\LICENSE-GPL")
    [System.IO.File]::WriteAllText("$innoDir\LICENSE-GPL.txt", $license, [System.Text.Encoding]::UTF8)
    New-Item -Path "$innoDir\make_appx" -ItemType Directory -Force
    New-Item -Path "$innoDir\appx" -ItemType Directory -Force
    New-Item -Path "$innoDir\bin" -ItemType Directory -Force
    New-Item -Path "$innoDir\tools" -ItemType Directory -Force

    rustup target add $target
}

function GenerateLicenses {
    . $PSScriptRoot/generate-licenses.ps1
}

function BuildLumaAndItsFriends {
    Write-Output "Building Luma, for channel: $channel"
    # Build zed.exe, cli.exe and auto-update-helper.exe
    cargo --config .cargo/bundle-config.toml build --locked --release --package zed --package cli --package auto_update_helper --target $target
    Copy-Item -Path ".\$CargoOutDir\zed.exe" -Destination "$innoDir\Luma.exe" -Force
    Copy-Item -Path ".\$CargoOutDir\cli.exe" -Destination "$innoDir\cli.exe" -Force
    Copy-Item -Path ".\$CargoOutDir\auto-update-helper.exe" -Destination "$innoDir\auto_update_helper.exe" -Force
    # Build explorer_command_injector.dll
    switch ($channel) {
        "stable" {
            cargo --config .cargo/bundle-config.toml build --locked --release --features stable --no-default-features --package explorer_command_injector --target $target
        }
        "preview" {
            cargo --config .cargo/bundle-config.toml build --locked --release --features preview --no-default-features --package explorer_command_injector --target $target
        }
        "nightly" {
            cargo --config .cargo/bundle-config.toml build --locked --release --features nightly --no-default-features --package explorer_command_injector --target $target
        }
        "dev" {
            cargo --config .cargo/bundle-config.toml build --locked --release --no-default-features --package explorer_command_injector --target $target
        }
        default { throw "Unsupported channel: $channel" }
    }
    Copy-Item -Path ".\$CargoOutDir\explorer_command_injector.dll" -Destination "$innoDir\luma_explorer_command_injector.dll" -Force
}

function BuildRemoteServer {
    Write-Output "Building remote_server for $target"
    cargo --config .cargo/bundle-config.toml build --locked --release --package remote_server --target $target

    # SSH clients expect remote_server.exe inside the archive.
    Copy-Item -Path ".\$CargoOutDir\remote-server.exe" -Destination "$innoDir\remote_server.exe" -Force
    $remoteServerSrc = (Resolve-Path "$innoDir\remote_server.exe").Path

    if ($canCodeSign) {
        Write-Output "Code signing remote_server.exe"
        & "$innoDir\sign.ps1" $remoteServerSrc
    }

    $remoteServerDst = "$env:ZED_WORKSPACE\target\zed-remote-server-windows-$Architecture.zip"
    Write-Output "Compressing remote_server to $remoteServerDst"
    Compress-Archive -Path $remoteServerSrc -DestinationPath $remoteServerDst -Force
    Remove-Item -Path $remoteServerSrc -Force

    Write-Output "Remote server compressed successfully"
}

function ZipLumaAndItsFriendsDebug {
    $items = @(
        ".\$CargoOutDir\zed.pdb",
        ".\$CargoOutDir\cli.pdb",
        ".\$CargoOutDir\auto_update_helper.pdb",
        ".\$CargoOutDir\explorer_command_injector.pdb",
        ".\$CargoOutDir\remote_server.pdb"
    )

    Compress-Archive -Path $items -DestinationPath ".\$CargoOutDir\zed-$env:RELEASE_VERSION-$env:ZED_RELEASE_CHANNEL.dbg.zip" -Force
}


function UploadToSentry {
    if (-not (Get-Command "sentry-cli" -ErrorAction SilentlyContinue)) {
        Write-Output "sentry-cli not found. skipping sentry upload."
        Write-Output "install with: 'winget install -e --id=Sentry.sentry-cli'"
        return
    }
    if ([string]::IsNullOrWhiteSpace($env:SENTRY_AUTH_TOKEN)) {
        Write-Output "missing SENTRY_AUTH_TOKEN. skipping sentry upload."
        return
    }
    Write-Output "Uploading zed debug symbols to sentry..."
    for ($i = 1; $i -le 3; $i++) {
        try {
            sentry-cli debug-files upload --include-sources --wait -p zed -o zed-dev $CargoOutDir
            break
        }
        catch {
            Write-Output "Sentry upload attempt $i failed: $_"
            if ($i -eq 3) {
                Write-Output "All sentry upload attempts failed"
                throw
            }
            Start-Sleep -Seconds 2
        }
    }
}

function MakeAppx {
    switch ($channel) {
        "stable" {
            $manifestFile = "$env:ZED_WORKSPACE\crates\explorer_command_injector\AppxManifest.xml"
        }
        "preview" {
            $manifestFile = "$env:ZED_WORKSPACE\crates\explorer_command_injector\AppxManifest-Preview.xml"
        }
        "nightly" {
            $manifestFile = "$env:ZED_WORKSPACE\crates\explorer_command_injector\AppxManifest-Nightly.xml"
        }
        "dev" {
            $manifestFile = "$env:ZED_WORKSPACE\crates\explorer_command_injector\AppxManifest-Dev.xml"
        }
    }
    Copy-Item -Path "$manifestFile" -Destination "$innoDir\make_appx\AppxManifest.xml"
    $resources = "$innoDir\make_appx\resources"
    New-Item -Path $resources -ItemType Directory -Force
    Add-Type -AssemblyName System.Drawing
    $icon = [System.Drawing.Icon]::new("$innoDir\$appIconName.ico", 256, 256)
    try {
        $source = $icon.ToBitmap()
        foreach ($size in 150, 44) {
            $logo = [System.Drawing.Bitmap]::new($source, $size, $size)
            try {
                $logo.Save("$resources\logo_$($size)x$size.png", [System.Drawing.Imaging.ImageFormat]::Png)
            } finally {
                $logo.Dispose()
            }
        }
    } finally {
        if ($source) { $source.Dispose() }
        $icon.Dispose()
    }

    # Add makeAppx.exe to Path
    $sdk = "C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64"
    $env:Path += ';' + $sdk
    makeAppx.exe pack /d "$innoDir\make_appx" /p "$innoDir\luma_explorer_command_injector.appx" /nv
}

function SignLumaAndItsFriends {
    if (-not $canCodeSign) {
        return
    }

    $files = "$innoDir\Luma.exe,$innoDir\cli.exe,$innoDir\auto_update_helper.exe,$innoDir\luma_explorer_command_injector.dll,$innoDir\luma_explorer_command_injector.appx"
    & "$innoDir\sign.ps1" $files
}

function DownloadConpty {
    $url = "https://github.com/microsoft/terminal/releases/download/v1.25.3131.0/Microsoft.Windows.Console.ConPTY.1.25.261109001.nupkg"
    $zipPath = ".\Microsoft.Windows.Console.ConPTY.1.25.261109001.zip"
    Invoke-WebRequest -Uri $url -OutFile $zipPath
    if ((Get-FileHash $zipPath -Algorithm SHA256).Hash -ne "2d4f846e9b59ab85977d4d15022c696b36e5400f6320608be1c75d3d0195fee7") {
        throw "ConPTY checksum mismatch"
    }
    Expand-Archive -Path $zipPath -DestinationPath ".\conpty" -Force
}

function CollectFiles {
    Move-Item -Path "$innoDir\luma_explorer_command_injector.appx" -Destination "$innoDir\appx\luma_explorer_command_injector.appx" -Force
    Move-Item -Path "$innoDir\luma_explorer_command_injector.dll" -Destination "$innoDir\appx\luma_explorer_command_injector.dll" -Force
    Move-Item -Path "$innoDir\cli.exe" -Destination "$innoDir\bin\Luma.exe" -Force
    Move-Item -Path "$innoDir\zed.sh" -Destination "$innoDir\bin\luma" -Force
    Move-Item -Path "$innoDir\auto_update_helper.exe" -Destination "$innoDir\tools\auto_update_helper.exe" -Force
    if($Architecture -eq "aarch64") {
        New-Item -Type Directory -Path "$innoDir\arm64" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\arm64\OpenConsole.exe" -Destination "$innoDir\arm64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\runtimes\win-arm64\native\conpty.dll" -Destination "$innoDir\conpty.dll" -Force
    }
    else {
        New-Item -Type Directory -Path "$innoDir\x64" -Force
        New-Item -Type Directory -Path "$innoDir\arm64" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\x64\OpenConsole.exe" -Destination "$innoDir\x64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\arm64\OpenConsole.exe" -Destination "$innoDir\arm64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\runtimes\win-x64\native\conpty.dll" -Destination "$innoDir\conpty.dll" -Force
    }
}

function BuildInstaller {
    $issFilePath = "$innoDir\zed.iss"
    switch ($channel) {
        "stable" {
            $appId = "{{49F47883-A320-4E1B-961D-A58B09C29AC1}"
            $appName = "Luma"
            $appMutex = "Luma-Editor-Stable-Instance-Mutex"
            $regValueName = "Luma"
            $appUserId = "Refinex.Luma"
        }
        "preview" {
            $appId = "{{49508439-ECC4-4078-8017-E2793DB4759C}"
            $appName = "Luma Preview"
            $appMutex = "Luma-Editor-Preview-Instance-Mutex"
            $regValueName = "LumaPreview"
            $appUserId = "Refinex.Luma.Preview"
        }
        "nightly" {
            $appId = "{{4FC77E3C-A440-4417-865B-9E5EABA65578}"
            $appName = "Luma Nightly"
            $appMutex = "Luma-Editor-Nightly-Instance-Mutex"
            $regValueName = "LumaNightly"
            $appUserId = "Refinex.Luma.Nightly"
        }
        "dev" {
            $appId = "{{DBC46499-3334-49A0-85C6-69EFED32C01F}"
            $appName = "Luma Dev"
            $appMutex = "Luma-Editor-Dev-Instance-Mutex"
            $regValueName = "LumaDev"
            $appUserId = "Refinex.Luma.Dev"
        }
        default {
            Write-Error "can't bundle installer for $channel."
            exit 1
        }
    }

    # The workflows still consume the upstream archive name.
    $appSetupName = if ($env:CI) { "Zed-$Architecture" } else { "Luma-$Architecture" }

    $definitions = @{
        "AppId"          = $appId
        "AppIconName"    = $appIconName
        "OutputDir"      = "$env:ZED_WORKSPACE\target"
        "AppSetupName"   = $appSetupName
        "AppName"        = $appName
        "AppDisplayName" = $appName
        "RegValueName"   = $regValueName
        "AppMutex"       = $appMutex
        "AppExeName"     = "Luma"
        "ResourcesDir"   = "$innoDir"
        "ShellNameShort" = $appName
        "AppUserId"      = $appUserId
        "Version"        = "$env:RELEASE_VERSION"
        "SourceDir"      = "$env:ZED_WORKSPACE"
        # The publisher ID suffix must change with the certificate subject in the Appx manifests.
        "AppxFullName"   = "${appUserId}_1.0.0.0_neutral__xty4qzn8p42et"
    }

    $defs = @()
    foreach ($key in $definitions.Keys) {
        $defs += "/d$key=`"$($definitions[$key])`""
    }

    $innoArgs = @($issFilePath) + $defs
    if($canCodeSign) {
        # Checked by zed.iss to decide whether to sign the installer.
        $env:ZED_SIGN_BUNDLE = "1"
        $signTool = "powershell.exe -ExecutionPolicy Bypass -File $innoDir\sign.ps1 `$f"
        $innoArgs += "/sDefaultsign=`"$signTool`""
    }

    # Execute Inno Setup
    Write-Host "🚀 Running Inno Setup: $innoSetupPath $innoArgs"
    $process = Start-Process -FilePath $innoSetupPath -ArgumentList $innoArgs -NoNewWindow -Wait -PassThru

    if ($process.ExitCode -eq 0) {
        Write-Host "✅ Inno Setup successfully compiled the installer"
        $script:setupPath = "target/$appSetupName.exe"
        if ($env:GITHUB_ENV) {
            Write-Output "SETUP_PATH=$script:setupPath" >> $env:GITHUB_ENV
        }
        $script:buildSuccess = $true
    }
    else {
        Write-Host "❌ Inno Setup failed: $($process.ExitCode)"
        $script:buildSuccess = $false
    }
}

ParseZedWorkspace
$innoDir = "$env:ZED_WORKSPACE\inno\$Architecture"
$debugArchive = "$CargoOutDir\zed-$env:RELEASE_VERSION-$env:ZED_RELEASE_CHANNEL.dbg.zip"
$debugStoreKey = "$env:ZED_RELEASE_CHANNEL/zed-$env:RELEASE_VERSION-$env:ZED_RELEASE_CHANNEL.dbg.zip"

CheckEnvironmentVariables
PrepareForBundle
GenerateLicenses
BuildLumaAndItsFriends
BuildRemoteServer
MakeAppx
SignLumaAndItsFriends
if ($env:CARGO_PROFILE_RELEASE_DEBUG -ne "0") {
    ZipLumaAndItsFriendsDebug
}
DownloadConpty
CollectFiles
python "$PSScriptRoot\prepare-code-quality" --target $target --output "$innoDir\code-quality"
if ($LASTEXITCODE -ne 0) {
    throw "Failed to prepare the code quality bundle"
}
python "$PSScriptRoot\prepare-code-quality" --jdtls-jdk --target $target --output "$innoDir\jdtls-jdk"
if ($LASTEXITCODE -ne 0) {
    throw "Failed to prepare the JDT LS JDK"
}
python "$PSScriptRoot\prepare-maven" "$innoDir\maven"
if ($LASTEXITCODE -ne 0) {
    throw "Failed to prepare the Maven bundle"
}
BuildInstaller

if($env:CI) {
    UploadToSentry
}

if ($buildSuccess) {
    Write-Output "Build successful"
    if ($Install) {
        Write-Output "Installing Luma..."
        Start-Process -FilePath "$env:ZED_WORKSPACE/$setupPath"
    }
    exit 0
}
else {
    Write-Output "Build failed"
    exit 1
}
