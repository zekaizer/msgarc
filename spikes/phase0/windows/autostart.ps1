# Run-key autostart check for a standard (non-administrator) user. Run from an elevated session.
#   autostart.ps1 -Phase register|logon-on|verify|cleanup -OtherUser <user> -PasswordFile <file>
# register: the standard user writes its own Run key (through a scheduled task, so with its own, limited token)
# logon-on: makes that user log on automatically at the next boot, so that the Run key is processed
# verify:   after the reboot, shows what the Run key started
# cleanup:  stops the process, removes the Run key and restores the logon settings
param(
    [Parameter(Mandatory)][ValidateSet('register', 'logon-on', 'verify', 'cleanup')][string]$Phase,
    [Parameter(Mandatory)][string]$OtherUser,
    [Parameter(Mandatory)][string]$PasswordFile
)

$exe = 'C:\spike\phase0\target\debug\spike-platform.exe'
$out = 'C:\spike\out'
$marker = "$out\autostart-marker.txt"
$run = 'HKCU\Software\Microsoft\Windows\CurrentVersion\Run'
$winlogon = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
$oobe = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\OOBE'
$saved = "$(Split-Path $PasswordFile)\logon-before.xml"
$password = Get-Content $PasswordFile
New-Item -ItemType Directory -Force $out | Out-Null
icacls $out /grant 'Users:(OI)(CI)M' | Out-Null

function Invoke-AsOther([string]$commandLine) {
    $file = "$out\task-$(Get-Random).log"
    $action = New-ScheduledTaskAction -Execute 'cmd.exe' -Argument "/c $commandLine > $file 2>&1"
    Register-ScheduledTask -TaskName 'msgarc-spike-task' -Action $action -User $OtherUser -Password $password -RunLevel Limited -Force | Out-Null
    Start-ScheduledTask 'msgarc-spike-task'
    do { Start-Sleep -Milliseconds 300 } while ((Get-ScheduledTask 'msgarc-spike-task').State -eq 'Running')
    Unregister-ScheduledTask 'msgarc-spike-task' -Confirm:$false
    Get-Content $file
}

switch ($Phase) {
    'register' {
        "## identity that writes the key"; Invoke-AsOther "$exe whoami"
        "## reg add"; Invoke-AsOther "reg add $run /v msgarc-spike /t REG_SZ /d `"$exe start-detached --marker $marker control serve msgarc-spike-auto`" /f"
        "## reg query"; Invoke-AsOther "reg query $run /v msgarc-spike"
    }
    'logon-on' {
        $before = Get-ItemProperty $winlogon
        @{
            AutoAdminLogon    = $before.AutoAdminLogon
            DefaultUserName   = $before.DefaultUserName
            DefaultDomainName = $before.DefaultDomainName
            HadPassword       = $null -ne $before.DefaultPassword
            HadOobeKey        = Test-Path $oobe
        } | Export-Clixml $saved
        Set-ItemProperty $winlogon AutoAdminLogon '1'
        Set-ItemProperty $winlogon DefaultUserName $OtherUser
        Set-ItemProperty $winlogon DefaultDomainName $env:COMPUTERNAME
        Set-ItemProperty $winlogon DefaultPassword $password
        # A new account otherwise stops at the privacy settings page before the desktop starts.
        New-Item $oobe -Force | Out-Null
        Set-ItemProperty $oobe DisablePrivacyExperience 1 -Type DWord
        "automatic logon set for $OtherUser; previous AutoAdminLogon=$($before.AutoAdminLogon)"
    }
    'verify' {
        "## sessions"; (quser 2>&1) | ForEach-Object { "$_" }
        "## marker written by the Run-key command"; if (Test-Path $marker) { Get-Content $marker } else { '(no marker)' }
        "## processes"
        Get-CimInstance Win32_Process -Filter "Name='spike-platform.exe'" | ForEach-Object {
            $owner = Invoke-CimMethod -InputObject $_ -MethodName GetOwner
            "pid=$($_.ProcessId) session=$($_.SessionId) owner=$($owner.User) args=$($_.CommandLine -replace '^\S+\s+', '')"
        }
        "## the same user reaches it"; Invoke-AsOther "$exe control call msgarc-spike-auto status"
        "## the administrator does not"; & $exe control call msgarc-spike-auto status --no-peer-check; "client exit=$LASTEXITCODE"
    }
    'cleanup' {
        "## stop"; Invoke-AsOther "$exe control call msgarc-spike-auto stop" | Select-Object -Last 1
        "## reg delete"; Invoke-AsOther "reg delete $run /v msgarc-spike /f"
        "## reg query"; Invoke-AsOther "reg query $run /v msgarc-spike"
        if (Test-Path $saved) {
            $before = Import-Clixml $saved
            Set-ItemProperty $winlogon AutoAdminLogon $before.AutoAdminLogon
            if (-not $before.HadPassword) { Remove-ItemProperty $winlogon DefaultPassword -ErrorAction SilentlyContinue }
            foreach ($name in 'DefaultUserName', 'DefaultDomainName') {
                if ($null -eq $before[$name]) { Remove-ItemProperty $winlogon $name -ErrorAction SilentlyContinue }
                else { Set-ItemProperty $winlogon $name $before[$name] }
            }
            if ($before.HadOobeKey) { Remove-ItemProperty $oobe DisablePrivacyExperience -ErrorAction SilentlyContinue }
            else { Remove-Item $oobe -Force -ErrorAction SilentlyContinue }
            Remove-Item $saved
        }
        $now = Get-ItemProperty $winlogon
        "logon settings now: AutoAdminLogon=$($now.AutoAdminLogon) DefaultUserName=[$($now.DefaultUserName)] DefaultPassword present=$($null -ne $now.DefaultPassword) oobe key=$(Test-Path $oobe)"
    }
}
