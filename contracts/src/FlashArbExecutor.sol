// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";

interface IBalancerVault {
    function flashLoan(
        address recipient,
        IERC20[] memory tokens,
        uint256[] memory amounts,
        bytes memory userData
    ) external;
}

interface IFlashLoanRecipient {
    function receiveFlashLoan(
        IERC20[] memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes memory userData
    ) external;
}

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
 * @title FlashArbExecutor
 * @notice Zero-fee Balancer V2 flash loan arbitrage executor with on-chain minProfit guard
 *         and atomic 50/50 treasury split.
 */
contract FlashArbExecutor is IFlashLoanRecipient {
    using SafeERC20 for IERC20;

    address public immutable owner;
    IBalancerVault public immutable vault;
    address public savingsWallet;
    uint256 public sweepThreshold;

    struct ArbParams {
        address routerA;
        address routerB;
        address tokenOut;
        uint256 minOnChainProfit;
    }

    event ArbitrageExecuted(
        address indexed asset,
        address indexed tokenOut,
        uint256 amountBorrowed,
        uint256 feePaid,
        uint256 netProfit,
        uint256 savingsTransferred,
        uint256 operatingRetained
    );

    event SavingsWalletUpdated(address indexed oldWallet, address indexed newWallet);
    event SweepThresholdUpdated(uint256 oldThreshold, uint256 newThreshold);
    event Withdrawn(address indexed token, address indexed to, uint256 amount);

    modifier onlyOwner() {
        require(msg.sender == owner, "Not owner");
        _;
    }

    constructor(address _balancerVault, address _savingsWallet, uint256 _sweepThreshold) {
        require(_balancerVault != address(0), "Invalid vault");
        require(_savingsWallet != address(0), "Invalid savings wallet");
        owner = msg.sender;
        vault = IBalancerVault(_balancerVault);
        savingsWallet = _savingsWallet;
        sweepThreshold = _sweepThreshold;
    }

    function setSweepThreshold(uint256 _newThreshold) external onlyOwner {
        uint256 old = sweepThreshold;
        sweepThreshold = _newThreshold;
        emit SweepThresholdUpdated(old, _newThreshold);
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
        uint256 _minOnChainProfit
    ) external onlyOwner {
        require(_asset != address(0) && _tokenOut != address(0), "Invalid token");
        require(_routerA != address(0) && _routerB != address(0), "Invalid router");
        require(_amount > 0, "Zero loan amount");

        IERC20[] memory tokens = new IERC20[](1);
        tokens[0] = IERC20(_asset);

        uint256[] memory amounts = new uint256[](1);
        amounts[0] = _amount;

        bytes memory userData = abi.encode(
            ArbParams({
                routerA: _routerA,
                routerB: _routerB,
                tokenOut: _tokenOut,
                minOnChainProfit: _minOnChainProfit
            })
        );

        vault.flashLoan(address(this), tokens, amounts, userData);
    }

    function receiveFlashLoan(
        IERC20[] memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes memory userData
    ) external override {
        require(msg.sender == address(vault), "Caller must be Balancer Vault");
        require(tokens.length == 1 && amounts.length == 1 && feeAmounts.length == 1, "Invalid flashloan array");

        IERC20 asset = tokens[0];
        uint256 amount = amounts[0];
        uint256 fee = feeAmounts[0];
        ArbParams memory arb = abi.decode(userData, (ArbParams));

        uint256 tokenOutReceived;
        {
            asset.forceApprove(arb.routerA, amount);
            address[] memory path1 = new address[](2);
            path1[0] = address(asset);
            path1[1] = arb.tokenOut;

            uint256[] memory amountsOut1 = IUniswapV2Router(arb.routerA).swapExactTokensForTokens(
                amount,
                0,
                path1,
                address(this),
                block.timestamp
            );
            tokenOutReceived = amountsOut1[1];
        }

        uint256 assetReceived;
        {
            IERC20(arb.tokenOut).forceApprove(arb.routerB, tokenOutReceived);
            address[] memory path2 = new address[](2);
            path2[0] = arb.tokenOut;
            path2[1] = address(asset);

            uint256[] memory amountsOut2 = IUniswapV2Router(arb.routerB).swapExactTokensForTokens(
                tokenOutReceived,
                0,
                path2,
                address(this),
                block.timestamp
            );
            assetReceived = amountsOut2[1];
        }

        uint256 amountOwed = amount + fee;
        require(assetReceived >= amountOwed + arb.minOnChainProfit, "Unprofitable trade");

        uint256 netProfit = assetReceived - amountOwed;
        uint256 savingsShare = netProfit > sweepThreshold ? (netProfit / 2) : 0;
        uint256 operatingRetained = netProfit - savingsShare;

        if (savingsShare > 0) {
            asset.safeTransfer(savingsWallet, savingsShare);
        }

        // Balancer V2 requires explicit transfer back to Vault before receiveFlashLoan returns
        asset.safeTransfer(address(vault), amountOwed);

        emit ArbitrageExecuted(
            address(asset),
            arb.tokenOut,
            amount,
            fee,
            netProfit,
            savingsShare,
            operatingRetained
        );
    }

    function withdraw(address _token) external onlyOwner {
        uint256 balance = IERC20(_token).balanceOf(address(this));
        require(balance > 0, "Zero balance");
        IERC20(_token).safeTransfer(owner, balance);
        emit Withdrawn(_token, owner, balance);
    }
}
