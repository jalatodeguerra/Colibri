# Installs `colibri` from a GitHub release (Windows, PowerShell 5.1 or later).
#
#   irm https://raw.githubusercontent.com/jalatodeguerra/Colibri/main/install.ps1 | iex
#   .\install.ps1 -Version 0.1.0 -Dir C:\tools\colibri
#
# -Version V   install release V (`0.1.0` or `v0.1.0`); the default is the latest release
# -Dir DIR     put colibri.exe in DIR; the default is ~\.colibri\bin
# -NoPath      do not add DIR to your user PATH
#
# $env:COLIBRI_INSTALL_BASE overrides where releases are fetched from (a folder or URL laid out
# like https://github.com/jalatodeguerra/Colibri/releases); the tests of this script use it.
param(
  [string]$Version = "",
  [string]$Dir = "",
  [switch]$NoPath
)

# The body is a script block so that, under `irm | iex`, its variables and the error
# preference do not leak into the caller's session. It reads the parameters above from the
# enclosing scope (splatting `@args` into it would pass `-Version` as a positional value).
& {

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

function Fail($message) { throw "install.ps1: $message" }

$base = $env:COLIBRI_INSTALL_BASE
if (-not $base) { $base = "https://github.com/jalatodeguerra/Colibri/releases" }
if (-not $Dir) { $Dir = Join-Path $HOME ".colibri\bin" }

# Windows PowerShell 5.1 may not offer TLS 1.2 by default: add it to the protocols the system
# allows, so that TLS 1.3 stays on where the system has it and is never asked for where it does
# not. `SystemDefault` (0) already lets the system choose, TLS 1.2 included.
if ($PSVersionTable.PSVersion.Major -lt 6) {
  try {
    $current = [Net.ServicePointManager]::SecurityProtocol
    if ([int]$current -ne 0) {
      [Net.ServicePointManager]::SecurityProtocol = $current -bor [Net.SecurityProtocolType]::Tls12
    }
  } catch {}
}

$arch = $env:PROCESSOR_ARCHITEW6432
if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
if ($arch -ne "AMD64") { Fail "no release of colibri for the $arch processor (only x86-64 Windows)" }
$target = "x86_64-pc-windows-msvc"

if ($Version) {
  $Version = $Version.TrimStart("v")
  $url = "$base/download/v$Version"
} else {
  $url = "$base/latest/download"
}

function Fetch($from, $to) {
  if ($from -match '^file://') {
    Copy-Item -LiteralPath ([Uri]$from).LocalPath -Destination $to
  } else {
    $maxAttempts = 3
    for ($attempt = 1; $attempt -le $maxAttempts; $attempt++) {
      try {
        Invoke-WebRequest -UseBasicParsing -Uri $from -OutFile $to
        return
      } catch {
        Remove-Item -Force -ErrorAction SilentlyContinue $to
        if ($attempt -eq $maxAttempts) { throw }
        Start-Sleep -Seconds $attempt
      }
    }
  }
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("colibri-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
  Write-Host "Fetching the checksums of the release ($url)"
  $sums = Join-Path $tmp "SHA256SUMS"
  try { Fetch "$url/SHA256SUMS" $sums } catch { Fail "cannot fetch $url/SHA256SUMS (is there such a release?)" }

  # The archive of this target; the checksum file names it, so the latest release needs no version here.
  $pattern = "^([0-9a-fA-F]{64}) +\*?(colibri-[^\\/\s]*-$([regex]::Escape($target))\.zip)\s*$"
  $found = $null
  foreach ($line in Get-Content $sums) {
    if ($line -match $pattern) { $found = $Matches; break }
  }
  if (-not $found) { Fail "this release has no archive for $target" }
  $want = $found[1].ToLower()
  $name = $found[2]

  Write-Host "Downloading $name"
  $zip = Join-Path $tmp $name
  try { Fetch "$url/$name" $zip } catch { Fail "cannot fetch $url/$name" }
  $got = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash.ToLower()
  if ($got -ne $want) { Fail "checksum mismatch for ${name}: wanted $want, got $got" }
  Write-Host "Checksum verified"

  $unpacked = Join-Path $tmp "unpacked"
  Expand-Archive -LiteralPath $zip -DestinationPath $unpacked
  $exe = Get-ChildItem -Path $unpacked -Recurse -Filter "colibri.exe" | Select-Object -First 1
  if (-not $exe) { Fail "the archive has no colibri.exe in it" }

  New-Item -ItemType Directory -Force -Path $Dir | Out-Null
  $dest = Join-Path $Dir "colibri.exe"
  $staged = Join-Path $Dir "colibri.exe.new"
  $old = Join-Path $Dir "colibri.exe.old"
  Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
  try {
    Copy-Item -LiteralPath $exe.FullName -Destination $staged -Force
    # A running colibri.exe cannot be overwritten, so rename it away after staging succeeds.
    if (Test-Path -LiteralPath $dest) {
      Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
      Move-Item -LiteralPath $dest -Destination $old -Force
    }
    try {
      Move-Item -LiteralPath $staged -Destination $dest -Force
    } catch {
      if ((Test-Path -LiteralPath $old) -and -not (Test-Path -LiteralPath $dest)) {
        Move-Item -LiteralPath $old -Destination $dest -Force -ErrorAction SilentlyContinue
      }
      throw
    }
    if (Test-Path -LiteralPath $old) {
      try {
        Remove-Item -LiteralPath $old -Force
      } catch [System.UnauthorizedAccessException], [System.IO.IOException] {
        # Currently executing colibri.exe.old cannot be deleted while it is still running.
      }
    }
  } finally {
    Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
  }
  Write-Host ("Installed " + (& $dest --version) + " to $dest")
} finally {
  Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $tmp
}

$full = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Dir).TrimEnd("\")
$onPath = ($env:PATH -split ";") | Where-Object { $_.TrimEnd("\") -ieq $full }
if (-not $onPath) {
  if ($NoPath) {
    Write-Host ""
    Write-Host "$full is not on your PATH. Add it in Settings > System > About > Advanced system settings > Environment Variables."
  } else {
    # Read unexpanded REG_EXPAND_SZ and write back as ExpandString so %VAR% entries are preserved.
    $regKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
    if (-not $regKey) {
      $regKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
    }
    $updated = $false
    try {
      $user = $regKey.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
      if (-not $user) { $user = "" }
      $entries = @($user -split ";" | Where-Object { $_ })
      if (-not ($entries | Where-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd("\") -ieq $full })) {
        $regKey.SetValue("Path", (($entries + $full) -join ";"), [Microsoft.Win32.RegistryValueKind]::ExpandString)
        $updated = $true
      }
    } finally {
      $regKey.Close()
    }
    if ($updated) {
      try {
        if (-not ("Win32.NativeMethods" -as [type])) {
          Add-Type -Namespace Win32 -Name NativeMethods -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Auto)]
public static extern IntPtr SendMessageTimeout(
  IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam,
  uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
        }
        $result = [UIntPtr]::Zero
        [void][Win32.NativeMethods]::SendMessageTimeout([IntPtr]0xffff, 0x1a, [UIntPtr]::Zero, "Environment", 2, 5000, [ref]$result)
      } catch {}
    }
    $env:PATH = "$full;$env:PATH"
    Write-Host ""
    Write-Host "Added $full to your user PATH. Open a new terminal for it to take effect everywhere."
  }
}
}
