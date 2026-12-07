param($Files, $Root, $Evidence, $Uuid, $Version)
$ErrorActionPreference = 'Stop'
$old = "Backtracking-$Version-Windows-x64-Setup.exe"
$new = 'Backtracking-0.2.3-Windows-x64-Setup.exe'
$stem = 'Backtracking-update-windows-x64'
$hashes = @{$old='6d2c45d586aec141da5647dd9800e39c9188072600ee254c2b5f6a2e40acd372'}
if ($Version -eq '0.2.2') { $hashes[$old]='dcb3291b0d2a19994b3180bb32adc2bed07c1556ddbe55664cfc9e21206ac353' }
Get-Content "$PSScriptRoot/SHA256SUMS" | ForEach-Object {
    $sha,$name = $_ -split '  '
    if ($name -eq $new -or $name.StartsWith($stem) -or $name.StartsWith('Backtracking-update-macos-arm64.json')) { $hashes[$name]=$sha }
}
function Gate($label) {
    Write-Host $label
    foreach ($name in $hashes.Keys) {
        $actual=(Get-FileHash "$Files/$name").Hash
        Write-Host "$actual $name"
        if ($actual -ne $hashes[$name]) { throw "Mismatch $name" }
    }
}
Get-CimInstance Win32_OperatingSystem | Select-Object Caption,Version,BuildNumber,OSArchitecture | Format-List
try { Get-MpComputerStatus | Select-Object AntivirusEnabled,RealTimeProtectionEnabled | Format-List } catch { Write-Host "Defender status unavailable $_" }
foreach ($path in 'HKLM:/SOFTWARE/Microsoft/Windows/CurrentVersion/Explorer','HKLM:/SOFTWARE/Policies/Microsoft/Windows/System') {
    Get-ItemProperty $path -ErrorAction SilentlyContinue | Select-Object SmartScreenEnabled,EnableSmartScreen,ShellSmartScreenLevel | Format-List
}
$dir="$Root/Install" -replace '/', '\'
$exe="$dir/Backtracking.exe"
function Install($name) {
    $p=Start-Process "$Files/$name" -ArgumentList "/S /VST3=0 /CLAP=0 /D=$dir" -Wait -PassThru
    if ($p.ExitCode -ne 0) { throw "Installer failed $($p.ExitCode)" }
}
function Launch {
    $p=Start-Process $exe -PassThru
    if ($p.WaitForExit(12000)) { throw "Early exit $($p.ExitCode)" }
    Write-Host "Alive 12s: $($p.Id) $($p.Path)"
    Stop-Process -Id $p.Id
    $p.WaitForExit()
}
$base="$env:LOCALAPPDATA/Backtracking"
$settings="$base/Settings"
$policy="$base/Updates/policy.json"
$folder="$Root/$Uuid"
$marker="$folder/marker.txt"
$wav="$folder/$Uuid.wav"
Gate 'W1'
Install $old
$oldBuild=Get-Content "$dir/BUILD-INFO.txt" -Raw
Write-Host $oldBuild
if (!$oldBuild.Contains("Setup $Version")) { throw 'Old version mismatch' }
$oldKey=[regex]::Match($oldBuild,'public key ([0-9a-fA-F]{64})').Groups[1].Value
Get-FileHash $exe
New-Item -Force -ItemType Directory $settings,"$base/Updates" | Out-Null
$seed=@{'history-seconds'='60';'show-level-meters'='0';'retain-silence'='1';'always-on-top'='1';'show-bar-lines'='1';'wav-force-mono'='1';'output-folder-cleanup-days'='7';'saved-snapshots-folder'=$folder;'output-folder'=$folder}
foreach ($key in $seed.Keys) { [IO.File]::WriteAllText("$settings/$key",$seed[$key]) }
[IO.File]::WriteAllText($policy,'{"mode":"automatic","skipped":null}')
[IO.File]::WriteAllText($marker,$Uuid)
function Snapshot($label) {
    $rows = foreach ($path in @((Get-ChildItem $settings -File).FullName)+@($policy,$marker,$wav)) {
        $item=Get-Item $path
        $content=if ($item.Extension -ne '.wav') { [IO.File]::ReadAllText($item.FullName) } else { 'PCM WAV' }
        [ordered]@{name=$item.Name;sha=(Get-FileHash $item.FullName).Hash;content=$content}
    }
    $rows | ConvertTo-Json | Set-Content "$Evidence/$label.json"
    Get-FileHash "$Evidence/$label.json" | Out-Host
    Get-Content "$Evidence/$label.json" | Out-Host
    return $rows
}
$before=Snapshot seeded
function Compare-Snapshot($label) {
    $current=Snapshot $label
    $diff=foreach ($entry in $before) {
        $match=@($current | Where-Object { $_.name -eq $entry.name })
        if ($match.Count -ne 1 -or $match[0].sha -ne $entry.sha) { $entry.name }
    }
    $added=@($current | Where-Object { $_.name -notin $before.name } | ForEach-Object { $_.name })
    Write-Host "Changed or missing: $diff; added: $added"
    if ($diff -or $added.Count) { throw "Persistence mismatch: $diff" }
}
Launch
Compare-Snapshot W1
$before=Snapshot before-install
Gate 'W2'
Install $new
$build=Get-Content "$dir/BUILD-INFO.txt" -Raw
Write-Host $build
if ($build -notmatch 'Setup 0\.2\.3' -or $build -notmatch 'd7ae0618af7b9dda2ed0503e2f480886190dd568') { throw 'Wrong native build' }
if ((Get-FileHash $exe).Hash -ne $hashes["$stem.exe"]) { throw 'Installed EXE mismatch' }
Compare-Snapshot after-install
foreach ($n in 1..2) { Gate "W2 launch $n"; Launch; Compare-Snapshot "W2-$n" }
Gate 'W3'
if (!$oldKey) { throw 'Old public key absent in actual installed BUILD-INFO' }
$newKey=Get-Content desktop/update-public-key.hex
$manifest="$Files/$stem.json"
$sig="$manifest.sig"
$payload="$Files/$stem.exe"
$zero="$Root/zero.sig"
[IO.File]::WriteAllBytes($zero,[byte[]]::new(64))
function Test-Receipt($label,$key,$json,$signature,$expectedVersion,$binary,$expected) {
    Gate "W3 $label"
    $out=cargo run --locked --quiet --manifest-path "$PSScriptRoot/win-protocol/Cargo.toml" -- $key $json $signature $expectedVersion $binary
    $cargoExit = $LASTEXITCODE
    if ($cargoExit -ne 0) { throw "Cargo probe failed for $label (exit $cargoExit)" }
    Write-Host "$label $out"
    if ($out -cne $expected) { throw "Unexpected decision for $label" }
}
$trust='REJECT manifest: The release signature does not match the trusted key.'
$wrong='REJECT manifest: The manifest does not match the requested Windows update.'
Test-Receipt Positive $newKey $manifest $sig 0.2.3 $payload 'ACCEPT version 0.2.3 size 13731328'
Test-Receipt OldKey $oldKey $manifest $sig 0.2.3 $payload $trust
Test-Receipt Zero $newKey $manifest $zero 0.2.3 $payload $trust
Test-Receipt Missing $newKey $manifest "$Root/absent.sig" 0.2.3 $payload 'REJECT manifest: The release has an invalid update signature.'
Test-Receipt Platform $newKey "$Files/Backtracking-update-macos-arm64.json" "$Files/Backtracking-update-macos-arm64.json.sig" 0.2.3 $payload $wrong
Test-Receipt Version $newKey $manifest $sig 0.2.4 $payload $wrong
Test-Receipt Payload $newKey $manifest $sig 0.2.3 "$Files/$new" 'REJECT artifact: The update download is incomplete.'
Gate 'W4 browser-zone specimen'
$specimen=Join-Path $Root 'Backtracking-W4.exe'
Copy-Item "$Files/$new" $specimen
Set-Content -LiteralPath $specimen -Stream Zone.Identifier -Value "[ZoneTransfer]`r`nZoneId=3"
if ((Get-FileHash $specimen).Hash -ne $hashes[$new]) { throw 'Zone specimen mismatch' }
Get-Content -LiteralPath $specimen -Stream Zone.Identifier
# Use the shell's default Open verb in the disposable runner; leave any prompts unanswered.
$job=Start-Job -ArgumentList $specimen -ScriptBlock {
    param($path)
    $info=[Diagnostics.ProcessStartInfo]::new($path)
    $info.UseShellExecute=$true
    $info.Verb='open'
    try { $child=[Diagnostics.Process]::Start($info); "Shell launch returned pid $($child.Id)" }
    catch { "Shell open result: $_" }
}
Start-Sleep -Seconds 15
Receive-Job $job
Get-Process | Where-Object { $_.ProcessName -like '*smartscreen*' -or $_.ProcessName -eq 'Backtracking-W4' } | Select-Object Id,ProcessName,MainWindowTitle | Format-Table
Write-Host "Shell worker state: $($job.State); interactive prompt and user response unverified."
Get-Content -LiteralPath $specimen -Stream Zone.Identifier
Stop-Job $job
