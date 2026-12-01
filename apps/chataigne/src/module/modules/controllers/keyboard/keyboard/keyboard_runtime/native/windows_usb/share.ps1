$ErrorActionPreference = 'Stop'

function Get-UsbState {
    $result = & $usbipd state
    if ($LASTEXITCODE -ne 0) { throw 'usbipd state failed' }
    return ($result | ConvertFrom-Json).Devices
}

# Open the events before binding. A cancelled request can complete UAC after its owner exits.
try {
    $stop = [Threading.EventWaitHandle]::OpenExisting($capture.name + '-stop')
    $ready = [Threading.EventWaitHandle]::OpenExisting($capture.name + '-ready')
    $owner = [Diagnostics.Process]::GetProcessById($capture.pid)
} catch { exit 11 }

$guid = $null
try {
    $serviceRules = @(Get-NetFirewallRule -DisplayName 'usbipd' -PolicyStore ActiveStore -ErrorAction SilentlyContinue |
        Where-Object { $_.Direction -eq 'Inbound' -and $_.Action -eq 'Allow' -and $_.Enabled -eq 'True' })
    foreach ($rule in $serviceRules) {
        $addresses = @($rule | Get-NetFirewallAddressFilter | ForEach-Object RemoteAddress)
        if (!$addresses.Count -or @($addresses | Where-Object { $_ -notin '127.0.0.1','127.0.0.1/32','127.0.0.0/8','::1','::1/128' }).Count) {
            exit 12
        }
    }

    $device = @(Get-UsbState | Where-Object { $_.InstanceId -eq $capture.instance -and $_.BusId -eq $capture.bus })
    if ($device.Count -ne 1 -or $device[0].IsForced -or $device[0].ClientIPAddress -or $stop.WaitOne(0) -or $owner.HasExited) { exit 11 }
    if (!$device[0].PersistedGuid) {
        & $usbipd bind --busid $capture.bus
        if ($LASTEXITCODE -ne 0) { exit 13 }
        # A bus ID can disappear on unplug. Unbind only the share recorded for this instance.
        $bound = @(Get-UsbState | Where-Object { $_.InstanceId -eq $capture.instance -and $_.PersistedGuid })
        if ($bound.Count -ne 1) { exit 13 }
        $guid = $bound[0].PersistedGuid
        if ($bound[0].BusId -ne $capture.bus) { exit 11 }
    }
    if (!$stop.WaitOne(0) -and !$owner.HasExited) {
        $ready.Set() | Out-Null
        while (!$stop.WaitOne(200) -and !$owner.HasExited) {}
    }
} catch {
    exit 13
} finally {
    if ($guid) { & $usbipd unbind --guid $guid }
}
