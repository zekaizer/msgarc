# Writes tests/golden/cache again: a synthetic Teams cache, written by Edge (the engine of WebView2)
# from dataset.js, one browser start per pass. Run on Windows in this folder:
#   pwsh -NoProfile -File run-gen.ps1
# It ends every Edge process of the machine. LevelDB's LOG files are left out of the result: they
# hold the path of the folder they were written in.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$edge = "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe"
$data = Join-Path $PSScriptRoot 'profile'
if (Test-Path $data) { Remove-Item -Recurse -Force $data }
$page = 'file:///' + ((Join-Path $PSScriptRoot 'gen.html') -replace '\\', '/')
function Stop-Edge {
    Get-Process msedge -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    while (Get-Process msedge -ErrorAction SilentlyContinue) { }
}
try {
    foreach ($pass in 1, 2, 3, 4) {
        Start-Process $edge -ArgumentList '--headless=new', '--disable-gpu', '--no-first-run', '--remote-debugging-port=9333', "--user-data-dir=$data", "$page`?pass=$pass" -RedirectStandardOutput "$data-out.txt" -RedirectStandardError "$data-err.txt"
        $title = ''
        while ($title -notmatch '^(done|failed)') {
            try { $title = [string](@(Invoke-RestMethod 'http://127.0.0.1:9333/json') | Where-Object { $_.type -eq 'page' } | Select-Object -First 1).title } catch { $title = '' }
        }
        "pass ${pass}: $title"
        if ($title -notmatch '^done') { throw $title }
        Stop-Edge
    }
} finally { Stop-Edge }
"Edge $((Get-Item $edge).VersionInfo.ProductVersion)"
$cache = Join-Path $PSScriptRoot 'cache'
if (Test-Path $cache) { Remove-Item -Recurse -Force $cache }
$written = Join-Path $data 'Default\IndexedDB'
Copy-Item -Recurse (Join-Path $written 'file__0.indexeddb.blob') (Join-Path $cache 'file__0.indexeddb.blob')
New-Item -ItemType Directory (Join-Path $cache 'file__0.indexeddb.leveldb') | Out-Null
Get-ChildItem (Join-Path $written 'file__0.indexeddb.leveldb') -File |
    Where-Object { $_.Name -match '^(\d+\.(ldb|log)|MANIFEST-\d+|CURRENT)$' } |
    Copy-Item -Destination (Join-Path $cache 'file__0.indexeddb.leveldb')
Remove-Item -Recurse -Force $data
Remove-Item "$data-out.txt", "$data-err.txt"
Get-ChildItem $cache -Recurse -File | ForEach-Object { '{0,10}  {1}' -f $_.Length, $_.FullName.Substring($cache.Length + 1) }
