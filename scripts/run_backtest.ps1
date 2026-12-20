param(
    [int]$Days = 30,
    [int]$Samples = 120,
    [double]$InfraCostInr = 4000.0,
    [double]$WinRate = 0.05
)

$env:PATH = "C:\Program Files\Rust stable MSVC 1.100\bin;$env:PATH"
.\target\release\backtest.exe --days $Days --samples $Samples --infra-cost-inr $InfraCostInr --win-rate $WinRate
