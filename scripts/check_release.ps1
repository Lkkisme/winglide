param(
    [string]$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path,
    [string]$BinaryPath = ""
)

$ErrorActionPreference = "Stop"

# Standard source hygiene checks: block hardcoded local user paths and raw API keys.
$SourcePatterns = @(
    @{ Name = "LocalUserPath"; Regex = '(?i)[A-Z]:\\Users\\[A-Za-z0-9._-]+\\' },
    @{ Name = "RawApiKey"; Regex = '\b(sk-[A-Za-z0-9_-]{24,}|ghp_[A-Za-z0-9]{30,}|AIza[0-9A-Za-z_-]{35})\b' }
)

$SkipExts = @(".png", ".jpg", ".jpeg", ".gif", ".mp4", ".ico", ".exe", ".dll", ".pdb", ".rlib", ".mcpb", ".zip")
$SkipFiles = @("scripts/check_release.ps1", ".gitleaks.toml")

$Violations = New-Object System.Collections.Generic.List[string]

$SkipDirs = @(".git", "target", "dist", "node_modules")
$Files = New-Object System.Collections.Generic.List[System.IO.FileInfo]
$Queue = New-Object System.Collections.Generic.Queue[System.IO.DirectoryInfo]
$Queue.Enqueue((Get-Item -LiteralPath $RepoRoot))
while ($Queue.Count -gt 0) {
    $dir = $Queue.Dequeue()
    foreach ($sub in $dir.GetDirectories()) {
        if ($SkipDirs -notcontains $sub.Name) {
            $Queue.Enqueue($sub)
        }
    }
    foreach ($fi in $dir.GetFiles()) {
        $rel = $fi.FullName.Substring($RepoRoot.Length).TrimStart('\', '/') -replace '\\', '/'
        if (($SkipExts -notcontains $fi.Extension.ToLowerInvariant()) -and ($SkipFiles -notcontains $rel)) {
            $Files.Add($fi)
        }
    }
}

foreach ($f in $Files) {
    $rel = $f.FullName.Substring($RepoRoot.Length).TrimStart('\', '/') -replace '\\', '/'
    $content = Get-Content -LiteralPath $f.FullName -Raw -ErrorAction SilentlyContinue
    if ([string]::IsNullOrEmpty($content)) { continue }
    foreach ($p in $SourcePatterns) {
        if ([regex]::IsMatch($content, $p.Regex)) {
            $Violations.Add("[SOURCE:$($p.Name)] $rel")
        }
    }
}

if (-not [string]::IsNullOrWhiteSpace($BinaryPath)) {
    if (-not (Test-Path -LiteralPath $BinaryPath)) {
        throw "Binary not found: $BinaryPath"
    }
    $bytes = [System.IO.File]::ReadAllBytes($BinaryPath)
    $ascii = [System.Text.Encoding]::ASCII.GetString($bytes)
    $unicode = [System.Text.Encoding]::Unicode.GetString($bytes)
    $pathPattern = '(?i)[A-Z]:\\Users\\[^\\/\x00-\x1F]+\\'
    $foundPath = [regex]::IsMatch($ascii, $pathPattern) -or
                 [regex]::IsMatch($unicode, $pathPattern)
    if (-not $foundPath -and $bytes.Length -gt 1) {
        $unalignedUnicode = [System.Text.Encoding]::Unicode.GetString($bytes, 1, $bytes.Length - 1)
        $foundPath = [regex]::IsMatch($unalignedUnicode, $pathPattern)
    }
    if ($foundPath) {
        $Violations.Add("[BINARY_LOCAL_USER_PATH] embedded local user path found in $BinaryPath (pass RUSTFLAGS --remap-path-prefix)")
    }
}

if ($Violations.Count -gt 0) {
    Write-Error ("Release hygiene check FAILED with {0} issue(s):`n{1}" -f $Violations.Count, ($Violations -join "`n"))
    exit 1
}

Write-Host "[check_release] PASS (0 source issues$(if ($BinaryPath) { ', 0 binary path leaks' }))" -ForegroundColor Green
