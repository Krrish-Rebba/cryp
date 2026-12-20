param(
    [int]$Blocks = 500,
    [long]$FromBlock = 0,
    [long]$ToBlock = 0,
    [int]$ChunkBlocks = 100,
    [string]$SwapScope = "all",
    [switch]$Resume,
    [string]$RpcUrl = "https://mainnet.base.org",
    [string]$OutDb = "mev_evidence.db",
    [string]$OutCsv = ""
)

# Read-only historical MEV & Aave V3 liquidation collector (never accesses PRIVATE_KEY or sends transactions)
$env:PATH = "C:\Program Files\Rust stable MSVC 1.100\bin;$env:PATH"
$cliArgs = @("--blocks", $Blocks, "--chunk-blocks", $ChunkBlocks, "--swap-scope", $SwapScope, "--rpc-url", $RpcUrl, "--out-db", $OutDb)
if ($FromBlock -gt 0) { $cliArgs += @("--from-block", $FromBlock) }
if ($ToBlock -gt 0) { $cliArgs += @("--to-block", $ToBlock) }
if ($Resume) { $cliArgs += "--resume" }
if (-not [string]::IsNullOrWhiteSpace($OutCsv)) { $cliArgs += @("--out-csv", $OutCsv) }
& .\target\release\mev_evidence.exe @cliArgs
