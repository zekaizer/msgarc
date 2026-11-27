# Named pipe control channel checks. Run from an elevated session of an administrator.
#   control.ps1 -OtherUser <local standard user> -PasswordFile <file holding that user's password>
# The other user runs through one-shot scheduled tasks, which needs the batch logon right
# (membership of "Performance Log Users" is enough).
param([Parameter(Mandatory)][string]$OtherUser, [Parameter(Mandatory)][string]$PasswordFile)

$exe = 'C:\spike\phase0\target\debug\spike-platform.exe'
$out = 'C:\spike\out'
New-Item -ItemType Directory -Force $out | Out-Null
icacls $out /grant 'Users:(OI)(CI)M' | Out-Null
$password = Get-Content $PasswordFile

function Start-Server([string]$name, [string]$sd, [string]$extra = '') {
    $log = "$out\server-$name.log"
    Remove-Item $log -ErrorAction SilentlyContinue
    $p = Start-Process $exe -ArgumentList "control serve $name --sd $sd $extra" -NoNewWindow -PassThru -RedirectStandardOutput $log
    $null = $p.Handle  # without this, ExitCode stays empty after the process ends
    Start-Sleep -Milliseconds 700
    $p
}

function Stop-Server($server, [string]$name) {
    & $exe control call $name stop --no-peer-check | Select-Object -Last 1
    $server.WaitForExit(3000) | Out-Null
    "server exit=$($server.ExitCode)"
    "-- server log"; Get-Content "$out\server-$name.log"
}

# Runs the spike binary as the other user and returns the file that receives its output.
function Start-AsOther([string]$arguments) {
    $file = "$out\task-$(Get-Random).log"
    $action = New-ScheduledTaskAction -Execute 'cmd.exe' -Argument "/c $exe $arguments > $file 2>&1"
    Register-ScheduledTask -TaskName 'msgarc-spike-task' -Action $action -User $OtherUser -Password $password -RunLevel Limited -Force | Out-Null
    Start-ScheduledTask 'msgarc-spike-task'
    $file
}

function Wait-AsOther([string]$file) {
    do { Start-Sleep -Milliseconds 300 } while ((Get-ScheduledTask 'msgarc-spike-task').State -eq 'Running')
    Unregister-ScheduledTask 'msgarc-spike-task' -Confirm:$false
    Get-Content $file
}

"## identity of this session"; & $exe whoami
"## identity of the other user"; Wait-AsOther (Start-AsOther 'whoami')

foreach ($sd in 'default', 'user', 'user-owner') {
    "## pipe security: $sd"
    $server = Start-Server "msgarc-spike-$sd" $sd
    "-- same user"; & $exe control call "msgarc-spike-$sd" status; "client exit=$LASTEXITCODE"
    "-- other user, own check disabled"; Wait-AsOther (Start-AsOther "control call msgarc-spike-$sd status --no-peer-check")
    Stop-Server $server "msgarc-spike-$sd"
}

"## second instance"
$server = Start-Server 'msgarc-spike-one' 'user-owner'
& $exe control serve msgarc-spike-one; "second serve exit=$LASTEXITCODE"
"-- other user tries to add an instance"; Wait-AsOther (Start-AsOther 'control serve msgarc-spike-one --sd everyone')
"-- through the network path \\localhost\pipe"; & $exe control call '\\localhost\pipe\msgarc-spike-one' status --no-peer-check; "client exit=$LASTEXITCODE"
Stop-Server $server 'msgarc-spike-one'

"## a server that does not reject remote clients, through \\localhost\pipe"
$server = Start-Server 'msgarc-spike-remote' 'user-owner' '--allow-remote'
& $exe control call '\\localhost\pipe\msgarc-spike-remote' status --no-peer-check; "client exit=$LASTEXITCODE"
Stop-Server $server 'msgarc-spike-remote'

"## no server"; & $exe control call msgarc-spike-none status; "client exit=$LASTEXITCODE"

"## the other user takes the pipe name first and opens it to everyone"
$log = Start-AsOther 'control serve msgarc-spike-squat --sd everyone --no-peer-check'
Start-Sleep -Milliseconds 1500
"-- our server"; & $exe control serve msgarc-spike-squat; "serve exit=$LASTEXITCODE"
"-- our client"; & $exe control call msgarc-spike-squat status; "client exit=$LASTEXITCODE"
"-- our client, own check disabled"; & $exe control call msgarc-spike-squat stop --no-peer-check; "client exit=$LASTEXITCODE"
"-- squatter log"; Wait-AsOther $log
