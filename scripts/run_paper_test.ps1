# Compiles FlashLoanArbitrage.sol, deploys to a running local Anvil Base fork (127.0.0.1:8545),
# updates CONTRACT_ADDRESS in .env, and starts cryp-arb-bot.exe in paper-trade mode (DRY_RUN=true).

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $repoRoot

Remove-Item Env:HTTP_PROXY, Env:HTTPS_PROXY -ErrorAction SilentlyContinue
$env:PATH = "C:\Program Files\Rust stable MSVC 1.100\bin;$env:USERPROFILE\.foundry\bin;$env:PATH"

$rpc = "http://127.0.0.1:8545"
$deployerKey = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"
$aaveProvider = "0xe20fCBdBfFC4Dd138cE8b2E6FBb6CB49777ad64D"
$savingsWallet = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"

Write-Host "Checking local Anvil fork at $rpc..."
cast chain-id --rpc-url $rpc | Out-Null

if (-not (Test-Path "$repoRoot\.env")) {
    Copy-Item "$repoRoot\.env.example" "$repoRoot\.env"
}

Write-Host "Compiling FlashLoanArbitrage.sol..."
$shortContracts = cmd /c "for %I in (`"$repoRoot\contracts`") do @echo %~sI"
$solc = "$env:USERPROFILE\.svm\0.8.20\solc-0.8.20.exe"
$binOut = & $solc --optimize --via-ir --base-path $shortContracts --allow-paths $shortContracts `
    "@aave/core-v3/=node_modules/@aave/core-v3/" `
    "@openzeppelin/contracts/=node_modules/@openzeppelin/contracts/" `
    --bin "$shortContracts\src\FlashLoanArbitrage.sol"
if ($LASTEXITCODE -ne 0) { throw "solc compilation failed" }

$lines = $binOut -split "`r?`n"
$header = $lines | Where-Object { $_ -match ":FlashLoanArbitrage\s*=======$" } | Select-Object -First 1
$idx = [Array]::IndexOf($lines, $header)
$bytecode = "0x" + $lines[$idx + 2].Trim()

$encodedArgs = (cast abi-encode "constructor(address,address)" $aaveProvider $savingsWallet).Trim()
$deployData = $bytecode + $encodedArgs.Substring(2)

Write-Host "Deploying FlashLoanArbitrage to Anvil..."
$receipt = cast send --rpc-url $rpc --private-key $deployerKey --create $deployData --json | ConvertFrom-Json
$contractAddr = $receipt.contractAddress
Write-Host "Deployed at: $contractAddr"

# Update CONTRACT_ADDRESS in .env
$envContent = Get-Content "$repoRoot\.env" -Raw
if ($envContent -match "CONTRACT_ADDRESS=.*") {
    $envContent = $envContent -replace "CONTRACT_ADDRESS=.*", "CONTRACT_ADDRESS=$contractAddr"
} else {
    $envContent += "`nCONTRACT_ADDRESS=$contractAddr`n"
}
Set-Content -Path "$repoRoot\.env" -Value $envContent -NoNewline

Write-Host "Starting cryp-arb-bot.exe (DRY_RUN paper testing)..."
& "$repoRoot\bot\target\release\cryp-arb-bot.exe"
