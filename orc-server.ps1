[CmdletBinding()]
param(
    [switch]$RenderOnly
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$root = $PSScriptRoot
$examplePath = Join-Path $root '.env.example'
$localPath = Join-Path $root '.env'

function Import-DotEnv([string]$Path, [System.Collections.Specialized.OrderedDictionary]$Values) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        return
    }

    foreach ($rawLine in [IO.File]::ReadAllLines($Path)) {
        $line = $rawLine.Trim()
        if ($line.Length -eq 0 -or $line.StartsWith('#')) {
            continue
        }
        $separator = $line.IndexOf('=')
        if ($separator -lt 1) {
            throw "Invalid environment entry in ${Path}: $rawLine"
        }
        $name = $line.Substring(0, $separator).Trim()
        if ($name -notmatch '^[A-Za-z_][A-Za-z0-9_]*$') {
            throw "Invalid environment name '$name' in $Path"
        }
        $value = $line.Substring($separator + 1).Trim()
        if ($value.Length -ge 2) {
            $first = $value[0]
            $last = $value[$value.Length - 1]
            if (($first -eq '"' -and $last -eq '"') -or ($first -eq "'" -and $last -eq "'")) {
                $value = $value.Substring(1, $value.Length - 2)
            }
        }
        $Values[$name] = $value
    }
}

function Resolve-FromRoot([string]$Value) {
    $path = if ([IO.Path]::IsPathRooted($Value)) { $Value } else { Join-Path $root $Value }
    return [IO.Path]::GetFullPath($path)
}

$config = [ordered]@{}
if (Test-Path -LiteralPath $localPath -PathType Leaf) {
    Import-DotEnv $localPath $config
}
else {
    Import-DotEnv $examplePath $config
}

foreach ($required in @('ORC_REPOSITORY', 'ORC_DOTNET', 'ORC_POWERSHELL', 'ORC_SETTLE_MS')) {
    if (-not $config.Contains($required) -or [String]::IsNullOrWhiteSpace([string]$config[$required])) {
        throw "Missing required setting $required in .env or .env.example"
    }
}

function Resolve-OrcCheckout([string]$Configured) {
    # Mirrors Preview's settings resolution: the path, its 'orc' child, then its parent.
    $candidates = @($Configured, [IO.Path]::Combine($Configured, 'orc'))
    $parent = [IO.Directory]::GetParent($Configured)
    if ($null -ne $parent) {
        $candidates += $parent.FullName
    }
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath ([IO.Path]::Combine($candidate, 'src', 'shared', 'Components.fs')) -PathType Leaf) {
            return $candidate
        }
    }
    return $null
}

$configuredRepository = Resolve-FromRoot ([string]$config['ORC_REPOSITORY'])
$repo = Resolve-OrcCheckout $configuredRepository
if ($null -eq $repo) {
    throw "ORC_REPOSITORY is not a complete ORC checkout: $configuredRepository (also checked its 'orc' child and parent)"
}
if ($repo -ne $configuredRepository) {
    Write-Host "Resolved ORC_REPOSITORY to $repo" -ForegroundColor DarkGray
}
$cache = $null
if ($config.Contains('ORC_CACHE') -and -not [String]::IsNullOrWhiteSpace([string]$config['ORC_CACHE'])) {
    $cache = Resolve-FromRoot ([string]$config['ORC_CACHE'])
}

$siteArguments = [Collections.Generic.List[string]]::new()
foreach ($entry in $config.GetEnumerator()) {
    if (-not ([string]$entry.Key).StartsWith('ORC_SITE_', [StringComparison]::OrdinalIgnoreCase)) {
        continue
    }
    $value = [string]$entry.Value
    if ($value -notmatch '^(?<source>[^:]+):(?<port>[0-9]+)$') {
        throw "Invalid $($entry.Key) value '$value'; expected SourceFolder:PORT"
    }
    $source = $Matches.source.Trim().TrimStart('/')
    $port = [uint16]::Parse($Matches.port)
    if ($port -eq 0) {
        throw "$($entry.Key) cannot use port 0"
    }
    $siteArguments.Add("$source=$port")
}
if ($siteArguments.Count -eq 0) {
    throw 'No ORC_SITE_* entries are enabled in .env or .env.example'
}

foreach ($command in @('cargo', [string]$config['ORC_DOTNET'], [string]$config['ORC_POWERSHELL'])) {
    Get-Command $command -ErrorAction Stop | Out-Null
}

$tempRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\', '/')
$session = Join-Path $tempRoot ("orc-preview-{0}-{1}" -f $PID, [Guid]::NewGuid().ToString('N'))
[IO.Directory]::CreateDirectory($session) | Out-Null
$session = [IO.Path]::GetFullPath($session)
if ([IO.Directory]::GetParent($session).FullName.TrimEnd('\', '/') -ne $tempRoot) {
    throw "Refusing to use an unexpected temporary directory: $session"
}

$manifest = Join-Path $root 'Cargo.toml'
# Cargo names the release binary after the target platform; only Windows adds .exe.
$binaryName = if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) { 'orc-preview.exe' } else { 'orc-preview' }
$binary = [IO.Path]::Combine($root, 'target', 'release', $binaryName)

try {
    Write-Host 'Building ORC Preview...' -ForegroundColor Cyan
    & cargo build --release --manifest-path $manifest
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }

    $arguments = [Collections.Generic.List[string]]::new()
    $arguments.Add('--orc-dir')
    $arguments.Add($repo)
    $arguments.Add('--output')
    $arguments.Add($session)
    if ($null -ne $cache) {
        $arguments.Add('--cache')
        $arguments.Add($cache)
    }
    $arguments.Add('--sites')
    $arguments.Add(($siteArguments -join ','))
    $arguments.Add('--settle-ms')
    $arguments.Add([string]$config['ORC_SETTLE_MS'])
    $arguments.Add('--dotnet')
    $arguments.Add([string]$config['ORC_DOTNET'])
    $arguments.Add('--powershell')
    $arguments.Add([string]$config['ORC_POWERSHELL'])
    if ($RenderOnly) {
        $arguments.Add('--render-only')
    }

    & $binary @arguments
    if ($LASTEXITCODE -ne 0) {
        throw "orc-preview failed with exit code $LASTEXITCODE"
    }
}
finally {
    if (Test-Path -LiteralPath $session) {
        $resolved = [IO.Path]::GetFullPath($session)
        if ([IO.Directory]::GetParent($resolved).FullName.TrimEnd('\', '/') -ne $tempRoot) {
            throw "Refusing to remove an unexpected directory: $resolved"
        }
        Remove-Item -LiteralPath $resolved -Recurse -Force
        Write-Host "Removed temporary preview environment: $resolved" -ForegroundColor DarkGray
    }
}
