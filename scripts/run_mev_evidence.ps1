param(
    [int]$Blocks = 500,
    [string]$RpcUrl = "https://mainnet.base.org",
    [string]$OutDb = "mev_evidence.db",
    [string]$OutCsv = "mev_evidence.csv"
)

# Read-only historical MEV & Aave V3 liquidation collector (never accesses PRIVATE_KEY or sends transactions)
$env:PATH = "C:\Program Files\Rust stable MSVC 1.100\bin;$env:PATH"
.\target\release\mev_evidence.exe --blocks $Blocks --rpc-url $RpcUrl --out-db $OutDb --out-csv $OutCsv
