param(
    [int]$Days = 30,
    [int]$Samples = 120,
    [double]$InfraCostInr = 0.0
)

$env:PATH = "C:\Program Files\Rust stable MSVC 1.100\bin;$env:PATH"
.\target\release\backtest.exe --days $Days --samples $Samples --infra-cost-inr $InfraCostInr
