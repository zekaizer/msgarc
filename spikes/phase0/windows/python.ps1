# What a Python plugin writes to a pipe, with and without the settings the host or the plugin can apply.
$exe = 'C:\spike\phase0\target\debug\spike-platform.exe'
$p = 'C:\spike\phase0\plugins'
python -c "import sys, locale; print('python', sys.version.split()[0], 'preferred', locale.getpreferredencoding(False), 'utf8_mode', sys.flags.utf8_mode)"
"ACP=" + (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Nls\CodePage').ACP + " PYTHONUTF8=[$env:PYTHONUTF8] PYTHONIOENCODING=[$env:PYTHONIOENCODING]"
"## naive plugin, environment untouched";     & $exe run-plugin --stdin-file $p\request.json -- python $p\naive.py
"## naive plugin, PYTHONUTF8=1";              & $exe run-plugin --env PYTHONUTF8=1 --stdin-file $p\request.json -- python $p\naive.py
"## naive plugin, PYTHONIOENCODING=utf-8";    & $exe run-plugin --env PYTHONIOENCODING=utf-8 --stdin-file $p\request.json -- python $p\naive.py
"## careful plugin, environment untouched";   & $exe run-plugin --stdin-file $p\request.json -- python $p\careful.py
"## naive plugin through the py launcher, PYTHONUTF8=1"; & $exe run-plugin --env PYTHONUTF8=1 --stdin-file $p\request.json -- py $p\naive.py
