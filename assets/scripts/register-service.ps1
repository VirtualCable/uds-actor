#Requires -RunAsAdministrator

$serviceName = "UDSActorService"
$binPath = "$PSScriptRoot\udsactor-service.exe"

if (-not (Test-Path $binPath)) {
    Write-Host "Error: Executable not found at $binPath. Please build the project first."
    exit 1
}

# Store the ImagePath quoted so SCM does not split it on the spaces of the install path.
& "$env:windir\System32\sc.exe" create "$serviceName" binPath="`"$binPath`"" start=auto
if ($LASTEXITCODE -eq 0) {
    Write-Host "Service '$serviceName' registered successfully."
} else {
    Write-Host "Failed to register service '$serviceName'."
}
