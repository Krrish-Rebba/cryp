# Compiles FlashArbExecutor.sol, deploys to a running local Anvil Base fork (127.0.0.1:8545),
# whitelists all Base DEX routers via setApprovedRouter, updates CONTRACT_ADDRESS in .env,
# and starts cryp-arb-bot.exe in DRY_RUN=true with real eth_estimateGas revert checking.

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $repoRoot

Remove-Item Env:HTTP_PROXY, Env:HTTPS_PROXY -ErrorAction SilentlyContinue
$env:PATH = "C:\Program Files\Rust stable MSVC 1.100\bin;$env:USERPROFILE\.foundry\bin;$env:PATH"

$rpc = "http://127.0.0.1:8545"
$deployerKey = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"
$balancerVault = "0xBA12222222228d8Ba445958a75a0704d566BF2C8"
$savingsWallet = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"
$sweepThreshold = if ($env:SWEEP_THRESHOLD_WEI) { $env:SWEEP_THRESHOLD_WEI } else { "500000000000000" } # 0.0005 ETH (~INR 150)

$routers = @(
    "0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24", # Uniswap V2
    "0x327Df1E6de05895d2ab08513aaDD9313Fe505d86", # BaseSwap
    "0x2626664c2603336E57B271c5C0b26F421741e481", # Uniswap V3 SwapRouter02
    "0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43", # Aerodrome V2
    "0xBE6D8f0d05cC4be24d5167a3eF062215bE6D18a5"  # Aerodrome Slipstream CL
)

Write-Host "Checking local Anvil fork at $rpc..."
cast chain-id --rpc-url $rpc | Out-Null

if (-not (Test-Path "$repoRoot\.env")) {
    Copy-Item "$repoRoot\.env.example" "$repoRoot\.env"
}

Write-Host "Compiling FlashArbExecutor.sol..."
$shortContracts = cmd /c "for %I in (`"$repoRoot\contracts`") do @echo %~sI"
$solc = "$env:USERPROFILE\.svm\0.8.20\solc-0.8.20.exe"
$binOut = & $solc --optimize --via-ir --base-path $shortContracts --include-path "$shortContracts\node_modules" `
    --bin "$shortContracts\src\FlashArbExecutor.sol"
if ($LASTEXITCODE -ne 0) { throw "solc compilation failed" }

$lines = $binOut -split "`r?`n"
$header = $lines | Where-Object { $_ -match ":FlashArbExecutor\s*=======$" } | Select-Object -First 1
$idx = [Array]::IndexOf($lines, $header)
$bytecode = "0x" + $lines[$idx + 2].Trim()

$encodedArgs = (cast abi-encode "constructor(address,address,uint256)" $balancerVault $savingsWallet $sweepThreshold).Trim()
$deployData = $bytecode + $encodedArgs.Substring(2)

Write-Host "Deploying FlashArbExecutor to Anvil..."
$receipt = cast send --rpc-url $rpc --private-key $deployerKey --create $deployData --json | ConvertFrom-Json
$contractAddr = $receipt.contractAddress
Write-Host "Deployed FlashArbExecutor at: $contractAddr"

foreach ($r in $routers) {
    Write-Host "Whitelisting router $r..."
    cast send --rpc-url $rpc --private-key $deployerKey $contractAddr "setApprovedRouter(address,bool)" $r true | Out-Null
}

# Update CONTRACT_ADDRESS and RPC_URL in .env for Anvil dry-run with real eth_estimateGas
$envContent = Get-Content "$repoRoot\.env" -Raw
if ($envContent -match "(?m)^CONTRACT_ADDRESS=.*") {
    $envContent = $envContent -replace "(?m)^CONTRACT_ADDRESS=.*", "CONTRACT_ADDRESS=$contractAddr"
} else {
    $envContent += "`nCONTRACT_ADDRESS=$contractAddr`n"
}
$envContent = $envContent -replace "(?m)^RPC_URL=.*", "RPC_URL=$rpc"
Set-Content -Path "$repoRoot\.env" -Value $envContent -NoNewline

Write-Host "Starting cryp-arb-bot.exe (DRY_RUN=true with deployed contract revert checks)..."
& "$repoRoot\target\release\cryp-arb-bot.exe"
