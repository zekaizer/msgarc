# Path, UNC and SQLite-on-a-share checks. Uses the administrative share of drive C through the loopback address.
$exe = 'C:\spike\phase0\target\debug\spike-platform.exe'
$out = 'C:\spike\out'
$unc = '\\localhost\C$\spike'
New-Item -ItemType Directory -Force $out | Out-Null

"LongPathsEnabled=" + (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\FileSystem').LongPathsEnabled
foreach ($path in "$out", "$unc\out", '//localhost/C$/spike/out', 'C:/spike/out', '\\?\C:\spike\out', 'C:\spike\phase0\..\out', "$unc\missing") {
    "## probe $path"; & $exe paths probe $path
}
"## long path, drive";  & $exe paths long $out
"## long path, UNC";    & $exe paths long "$unc\out"

"## run an executable from the share, working directory on the share"
& $exe run-plugin --cwd "$unc\out" -- "$unc\phase0\target\debug\spike-platform.exe" emit 16 --expect
"## run a Python script from the share"
& $exe run-plugin --env PYTHONUTF8=1 --stdin-file C:\spike\phase0\plugins\request.json -- python "$unc\phase0\plugins\naive.py"
"## cmd.exe with a UNC working directory"
& $exe run-plugin --cwd "$unc\out" -- cmd /c cd

foreach ($db in "$out\lock-local.db", "$unc\out\lock-unc.db") {
    Remove-Item "$db*" -ErrorAction SilentlyContinue
    "## sqlite exclusive-lock WAL: $db"; & $exe sqlite lock $db
}
"## the same share as a mapped drive"
net use S: "$unc\out" | Out-Null
& $exe paths probe 'S:\'
Remove-Item 'S:\lock-mapped.db*' -ErrorAction SilentlyContinue
& $exe sqlite lock 'S:\lock-mapped.db'
net use S: /delete | Out-Null
