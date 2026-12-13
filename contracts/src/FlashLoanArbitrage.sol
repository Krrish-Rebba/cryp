// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import {FlashLoanSimpleReceiverBase} from "@aave/core-v3/contracts/flashloan/base/FlashLoanSimpleReceiverBase.sol";
import {IPoolAddressesProvider} from "@aave/core-v3/contracts/interfaces/IPoolAddressesProvider.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";

interface IUniswapV2Router {
    function swapExactTokensForTokens(
        uint256 amountIn,
        uint256 amountOutMin,
        address[] calldata path,
        address to,
        uint256 deadline
    ) external returns (uint256[] memory amounts);
}

/**
 * @title FlashLoanArbitrage
 * @notice Generalized Aave V3 simple flash-loan arbitrage receiver with atomic 50/50 treasury split.
 */
contract FlashLoanArbitrage is FlashLoanSimpleReceiverBase {
    using SafeERC20 for IERC20;

    address public immutable owner;
    address public savingsWallet;

    struct ArbParams {
        address routerA;
        address routerB;
        address tokenOut;
        uint256 minProfit;
    }

    event ArbitrageExecuted(
        address indexed asset,
        address indexed tokenOut,
        uint256 amountBorrowed,
        uint256 premium,
        uint256 netProfit,
        uint256 savingsTransferred,
        uint256 operatingRetained
    );

    event SavingsWalletUpdated(address indexed oldWallet, address indexed newWallet);
    event Withdrawn(address indexed token, address indexed to, uint256 amount);

    modifier onlyOwner() {
        require(msg.sender == owner, "Not owner");
        _;
    }

    constructor(
        address _addressProvider,
        address _savingsWallet
    ) FlashLoanSimpleReceiverBase(IPoolAddressesProvider(_addressProvider)) {
        require(_savingsWallet != address(0), "Invalid savings wallet");
        owner = msg.sender;
        savingsWallet = _savingsWallet;
    }

    function setSavingsWallet(address _newSavingsWallet) external onlyOwner {
        require(_newSavingsWallet != address(0), "Invalid savings wallet");
        address old = savingsWallet;
        savingsWallet = _newSavingsWallet;
        emit SavingsWalletUpdated(old, _newSavingsWallet);
    }

    function executeArbitrage(
        address _asset,
        uint256 _amount,
        address _routerA,
        address _routerB,
        address _tokenOut,
        uint256 _minProfit
    ) external onlyOwner {
        require(_asset != address(0) && _tokenOut != address(0), "Invalid token");
        require(_routerA != address(0) && _routerB != address(0), "Invalid router");
        require(_amount > 0, "Zero loan amount");

        bytes memory params = abi.encode(
            ArbParams({
                routerA: _routerA,
                routerB: _routerB,
                tokenOut: _tokenOut,
                minProfit: _minProfit
            })
        );

        POOL.flashLoanSimple(address(this), _asset, _amount, params, 0);
    }

    function executeOperation(
        address asset,
        uint256 amount,
        uint256 premium,
        address initiator,
        bytes calldata params
    ) external override returns (bool) {
        require(msg.sender == address(POOL), "Caller must be Pool");
        require(initiator == address(this), "Initiator must be this contract");

        ArbParams memory arb = abi.decode(params, (ArbParams));

        // 1. Swap borrowed asset -> tokenOut on Router A
        IERC20(asset).forceApprove(arb.routerA, amount);
        address[] memory path1 = new address[](2);
        path1[0] = asset;
        path1[1] = arb.tokenOut;

        uint256[] memory amountsOut1 = IUniswapV2Router(arb.routerA).swapExactTokensForTokens(
            amount,
            0,
            path1,
            address(this),
            block.timestamp
        );
        uint256 tokenOutReceived = amountsOut1[1];

        // 2. Swap tokenOut -> asset on Router B
        IERC20(arb.tokenOut).forceApprove(arb.routerB, tokenOutReceived);
        address[] memory path2 = new address[](2);
        path2[0] = arb.tokenOut;
        path2[1] = asset;

        uint256[] memory amountsOut2 = IUniswapV2Router(arb.routerB).swapExactTokensForTokens(
            tokenOutReceived,
            0,
            path2,
            address(this),
            block.timestamp
        );
        uint256 assetReceived = amountsOut2[1];

        // 3. Verify profitability against flash loan principal + premium + minProfit
        uint256 amountOwed = amount + premium;
        require(assetReceived >= amountOwed + arb.minProfit, "Unprofitable trade");

        // 4. Atomic 50/50 treasury split of net profit from this trade
        uint256 netProfit = assetReceived - amountOwed;
        uint256 savingsShare = netProfit / 2;
        uint256 operatingRetained = netProfit - savingsShare;

        if (savingsShare > 0) {
            IERC20(asset).safeTransfer(savingsWallet, savingsShare);
        }

        // 5. Approve Aave Pool to pull amount + premium
        IERC20(asset).forceApprove(address(POOL), amountOwed);

        emit ArbitrageExecuted(
            asset,
            arb.tokenOut,
            amount,
            premium,
            netProfit,
            savingsShare,
            operatingRetained
        );

        return true;
    }

    function withdraw(address _token) external onlyOwner {
        uint256 balance = IERC20(_token).balanceOf(address(this));
        require(balance > 0, "Zero balance");
        IERC20(_token).safeTransfer(owner, balance);
        emit Withdrawn(_token, owner, balance);
    }
}
