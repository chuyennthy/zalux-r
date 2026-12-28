# Auto-update launcher for zalux-r (with local API mod)
$ErrorActionPreference = "SilentlyContinue"

$Repo       = "chuyennthy/zalux-r"
$AppDir     = "C:\Users\V\zalux-r\target\release"
$ExePath    = Join-Path $AppDir "zalux-r.exe"
$VerFile    = Join-Path $AppDir "api_release_tag.txt"
$ApiUrl     = "https://api.github.com/repos/$Repo/releases/latest"

try {
    $headers = @{ "User-Agent" = "zalux-autoupdate-launcher" }
    $release = Invoke-RestMethod -Uri $ApiUrl -Headers $headers -TimeoutSec 10
    $latestTag = $release.tag_name
    $currentTag = if (Test-Path $VerFile) { (Get-Content $VerFile -Raw).Trim() } else { "" }

    if ($latestTag -and ($latestTag -ne $currentTag)) {
        $asset = $release.assets | Where-Object { $_.name -eq "zalux-r.exe" } | Select-Object -First 1
        if ($asset -and $asset.browser_download_url) {
            $tmpExe = Join-Path $env:TEMP "zalux-r-update.exe"
            Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $tmpExe -UseBasicParsing -TimeoutSec 120
            if ((Test-Path $tmpExe) -and ((Get-Item $tmpExe).Length -gt 1000000)) {
                Get-Process -Name "zalux-r" -ErrorAction SilentlyContinue | Stop-Process -Force
                Start-Sleep -Milliseconds 600
                Move-Item -Path $tmpExe -Destination $ExePath -Force
                Set-Content -Path $VerFile -Value $latestTag -NoNewline
            }
        }
    }
} catch {
    # Offline or rate-limited: silently continue and launch current binary
}

if (Test-Path $ExePath) {
    $running = Get-Process -Name "zalux-r" -ErrorAction SilentlyContinue
    if (-not $running) {
        Start-Process -FilePath $ExePath -WorkingDirectory $AppDir
    }
}
