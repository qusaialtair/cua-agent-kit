#Requires -Version 5.1
<#
.SYNOPSIS
Zero-Python Windows PowerShell 5.1 unit and integration tests for install.ps1.
Uses isolated temporary USERPROFILE/HOME directories and a dummy cua-driver.exe.
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
$Installer = Join-Path $Root "install.ps1"
$Passed = 0
$Failed = 0

function Assert-True([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw "Assertion failed: $Message" }
}

function Invoke-Test([string]$Name, [scriptblock]$Body) {
    try {
        & $Body
        $script:Passed++
        Write-Host "[PASS] $Name"
    } catch {
        $script:Failed++
        Write-Host "[FAIL] $Name :: $($_.Exception.Message)"
    }
}

function New-TempDir {
    $dir = Join-Path $env:TEMP ("cua-kit-ps-test-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    return $dir
}

function New-DummyDriver([string]$Dir) {
    $exe = Join-Path $Dir "cua-driver.exe"
    $code = 'public class Program { public static void Main() { System.Console.WriteLine("cua-driver 0.0-test"); } }'
    Add-Type -TypeDefinition $code -OutputAssembly $exe -OutputType ConsoleApplication
    return $exe
}

function Invoke-InstallerWithTempHome([string]$HomeDir, [string[]]$InstallerArgs) {
    $origUserProfile = $env:USERPROFILE
    $origHome = $env:HOME
    $argJson = ConvertTo-Json -Compress -InputObject @($InstallerArgs)
    $runner = @"
`$env:USERPROFILE = '$($HomeDir.Replace("'", "''"))'
`$env:HOME = '$($HomeDir.Replace("'", "''"))'
`$argsList = @('$($Installer.Replace("'", "''"))') + @(ConvertFrom-Json '$($argJson.Replace("'", "''"))')
& powershell.exe -NoProfile -ExecutionPolicy Bypass -File @argsList
exit `$LASTEXITCODE
"@
    $encoded = [Convert]::ToBase64String([System.Text.Encoding]::Unicode.GetBytes($runner))
    $pinfo = New-Object System.Diagnostics.ProcessStartInfo
    $pinfo.FileName = "powershell.exe"
    $pinfo.Arguments = "-NoProfile -EncodedCommand $encoded"
    $pinfo.RedirectStandardOutput = $true
    $pinfo.RedirectStandardError = $true
    $pinfo.UseShellExecute = $false
    $proc = [System.Diagnostics.Process]::Start($pinfo)
    $stdout = $proc.StandardOutput.ReadToEnd()
    $stderr = $proc.StandardError.ReadToEnd()
    $proc.WaitForExit()
    $env:USERPROFILE = $origUserProfile
    $env:HOME = $origHome
    return [pscustomobject]@{
        ExitCode = $proc.ExitCode
        Output = $stdout + "`n" + $stderr
    }
}

$scratch = New-TempDir
try {
    $dummyDir = Join-Path $scratch "bin"
    New-Item -ItemType Directory -Force -Path $dummyDir | Out-Null
    $dummyDriver = New-DummyDriver $dummyDir

    Invoke-Test "PSParser syntax check on install.ps1" {
        $errors = $null
        [System.Management.Automation.PSParser]::Tokenize((Get-Content -Raw -LiteralPath $Installer), [ref]$errors) | Out-Null
        Assert-True ($errors.Count -eq 0) "Found $($errors.Count) parser errors"
    }

    Invoke-Test "Dry-run writes zero files" {
        $homeDir = Join-Path $scratch "dryrun"
        New-Item -ItemType Directory -Force -Path $homeDir | Out-Null
        $res = Invoke-InstallerWithTempHome $homeDir @("-DryRun", "-SkipDriverInstall", "-DriverPath", $dummyDriver, "-Agents", "antigravity,claude,codex,cursor,gemini")
        Assert-True ($res.ExitCode -eq 0) "Exit $($res.ExitCode): $($res.Output)"
        Assert-True ($res.Output -match '\[dry-run\]') "Expected [dry-run] output"
        $files = @(Get-ChildItem -LiteralPath $homeDir -Recurse -File)
        Assert-True ($files.Count -eq 0) "Expected 0 files written, found $($files.Count)"
    }

    Invoke-Test "0-byte mcp_config.json and whitespace .claude.json merge cleanly" {
        $homeDir = Join-Path $scratch "emptyjson"
        $agyPath = Join-Path $homeDir ".gemini\config\mcp_config.json"
        $claudePath = Join-Path $homeDir ".claude.json"
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $agyPath) | Out-Null
        [System.IO.File]::WriteAllText($agyPath, "", [System.Text.UTF8Encoding]::new($false))
        [System.IO.File]::WriteAllText($claudePath, "  `r`n`t ", [System.Text.UTF8Encoding]::new($false))

        $res = Invoke-InstallerWithTempHome $homeDir @("-DriverPath", $dummyDriver, "-Agents", "antigravity,claude")
        Assert-True ($res.ExitCode -eq 0) "Exit $($res.ExitCode): $($res.Output)"
        $agyJson = Get-Content -Raw -LiteralPath $agyPath | ConvertFrom-Json
        $claudeJson = Get-Content -Raw -LiteralPath $claudePath | ConvertFrom-Json
        Assert-True ($agyJson.mcpServers."cua-driver".args[0] -eq "mcp") "Antigravity entry args mismatch"
        Assert-True ($claudeJson.mcpServers."cua-driver".type -eq "stdio") "Claude entry type mismatch"
    }

    Invoke-Test "Non-object JSON config is refused without overwrite" {
        $homeDir = Join-Path $scratch "badjson"
        $agyPath = Join-Path $homeDir ".gemini\config\mcp_config.json"
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $agyPath) | Out-Null
        [System.IO.File]::WriteAllText($agyPath, "[]", [System.Text.UTF8Encoding]::new($false))

        $res = Invoke-InstallerWithTempHome $homeDir @("-DriverPath", $dummyDriver, "-Agents", "antigravity")
        Assert-True ($res.ExitCode -ne 0) "Expected non-zero exit code on array JSON"
        Assert-True ($res.Output -match "refusing to merge non-object JSON") "Missing refusal message: $($res.Output)"
        Assert-True ((Get-Content -Raw -LiteralPath $agyPath) -eq "[]") "Original file was modified"
    }

    Invoke-Test "Existing unrelated MCP server is preserved" {
        $homeDir = Join-Path $scratch "preserve"
        $agyPath = Join-Path $homeDir ".gemini\config\mcp_config.json"
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $agyPath) | Out-Null
        [System.IO.File]::WriteAllText($agyPath, '{"mcpServers":{"other":{"command":"other.exe","args":["--ok"]}}}', [System.Text.UTF8Encoding]::new($false))

        $res = Invoke-InstallerWithTempHome $homeDir @("-DriverPath", $dummyDriver, "-Agents", "antigravity")
        Assert-True ($res.ExitCode -eq 0) "Exit $($res.ExitCode): $($res.Output)"
        $json = Get-Content -Raw -LiteralPath $agyPath | ConvertFrom-Json
        Assert-True ($json.mcpServers.other.command -eq "other.exe") "Unrelated MCP server lost"
        Assert-True ($json.mcpServers."cua-driver".args[0] -eq "mcp") "cua-driver missing"
    }

    Invoke-Test "Antigravity installs global skills and hybrid skills idempotently" {
        $homeDir = Join-Path $scratch "agyskills"
        New-Item -ItemType Directory -Force -Path $homeDir | Out-Null

        $first = Invoke-InstallerWithTempHome $homeDir @("-DriverPath", $dummyDriver, "-Agents", "antigravity", "-HybridSkills", "fusion360,excel")
        Assert-True ($first.ExitCode -eq 0) "First exit $($first.ExitCode): $($first.Output)"
        foreach ($name in @("cua-computer-use", "hybrid-chromium-browser", "small-model-cascade", "hybrid-fusion360", "hybrid-excel")) {
            Assert-True (Test-Path (Join-Path $homeDir ".gemini\config\skills\$name\SKILL.md")) "Missing .gemini skill $name"
            Assert-True (Test-Path (Join-Path $homeDir ".agents\skills\$name\SKILL.md")) "Missing .agents skill $name"
        }
        $backupsFirst = @(Get-ChildItem -LiteralPath $homeDir -Recurse -Filter "*.bak-*")

        $second = Invoke-InstallerWithTempHome $homeDir @("-DriverPath", $dummyDriver, "-Agents", "antigravity", "-HybridSkills", "fusion360,excel")
        Assert-True ($second.ExitCode -eq 0) "Second exit $($second.ExitCode): $($second.Output)"
        Assert-True ($second.Output -match "unchanged:") "Expected unchanged: on second run"
        $backupsSecond = @(Get-ChildItem -LiteralPath $homeDir -Recurse -Filter "*.bak-*")
        Assert-True ($backupsSecond.Count -eq $backupsFirst.Count) "Unexpected extra backups on second run"
    }

    Invoke-Test "Invalid hybrid skill name exits non-zero" {
        $homeDir = Join-Path $scratch "badhybrid"
        New-Item -ItemType Directory -Force -Path $homeDir | Out-Null
        $res = Invoke-InstallerWithTempHome $homeDir @("-DriverPath", $dummyDriver, "-Agents", "antigravity", "-HybridSkills", "nonexistent-app")
        Assert-True ($res.ExitCode -ne 0) "Expected failure for invalid hybrid skill"
        Assert-True ($res.Output -match "unsupported hybrid skill") "Missing error detail: $($res.Output)"
    }

    Invoke-Test "Select-GitHubDriverAsset skips nightly and selects x86_64/arm64" {
        $ast = [System.Management.Automation.Language.Parser]::ParseFile($Installer, [ref]$null, [ref]$null)
        $fnAst = $ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq "Select-GitHubDriverAsset" }, $true) | Select-Object -First 1
        Assert-True ($null -ne $fnAst) "Could not find Select-GitHubDriverAsset in install.ps1"
        . ([scriptblock]::Create($fnAst.Extent.Text))

        $mockReleases = @(
            [pscustomobject]@{
                tag_name = "nightly-cua-driver-rs-v0.69.1-nightly.20261130"
                assets = @(
                    [pscustomobject]@{ name = "cua-driver-rs-0.69.1-windows-x86_64-binary.zip"; browser_download_url = "https://example/nightly.zip" }
                )
            },
            [pscustomobject]@{
                tag_name = "cua-driver-rs-v0.69.0"
                assets = @(
                    [pscustomobject]@{ name = "cua-driver-rs-0.69.0-windows-arm64-binary.zip"; browser_download_url = "https://example/arm64.zip" },
                    [pscustomobject]@{ name = "cua-driver-rs-0.69.0-windows-x86_64-binary.zip"; browser_download_url = "https://example/x64.zip" }
                )
            }
        )
        $x64 = Select-GitHubDriverAsset -Releases $mockReleases -Arch "x86_64"
        $arm = Select-GitHubDriverAsset -Releases $mockReleases -Arch "arm64"
        Assert-True ($null -ne $x64 -and $x64.Tag -eq "cua-driver-rs-v0.69.0" -and $x64.DownloadUrl -eq "https://example/x64.zip") "x86_64 selection mismatch"
        Assert-True ($null -ne $arm -and $arm.Tag -eq "cua-driver-rs-v0.69.0" -and $arm.DownloadUrl -eq "https://example/arm64.zip") "arm64 selection mismatch"
    }
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host ""
Write-Host "Summary: $Passed passed, $Failed failed"
if ($Failed -gt 0) { exit 1 }
exit 0
