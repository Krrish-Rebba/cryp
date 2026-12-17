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

interface IUniswapV3SwapRouter02 {
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }

    function exactInputSingle(ExactInputSingleParams calldata params) external payable returns (uint256 amountOut);
}

interface IAerodromeRouter {
    struct Route {
        address from;
        address to;
        bool stable;
        address factory;
    }

    function swapExactTokensForTokens(
        uint256 amountIn,
        uint256 amountOutMin,
        Route[] calldata routes,
        address to,
        uint256 deadline
    ) external returns (uint256[] memory amounts);
}

interface IAerodromeSlipstreamRouter {
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        int24 tickSpacing;
        address recipient;
        uint256 deadline;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }

    function exactInputSingle(ExactInputSingleParams calldata params) external payable returns (uint256 amountOut);
}

/**
 * @title FlashArbExecutor
 * @notice Zero-fee Balancer V2 flash loan arbitrage executor supporting Uniswap V2,
 *         Uniswap V3 SwapRouter02, Aerodrome V2, and Aerodrome Slipstream (CL),
 *         with on-chain minProfit guard and conditional >sweepThreshold 50/50 split.
 */
contract FlashArbExecutor is IFlashLoanRecipient {
    using SafeERC20 for IERC20;

    enum DexKind {
        UniswapV2,
        UniswapV3,
        AerodromeV2,
        AerodromeCL
    }

    struct SwapLeg {
        DexKind kind;
        address router;
        address factory;
        int24 feeOrTickSpacing;
        bool stable;
    }

    struct ArbParams {
        SwapLeg[] legs;
        address[] pathTokens;
        uint256 minOnChainProfit;
    }

    address public immutable owner;
    IBalancerVault public immutable vault;
    address public savingsWallet;
    uint256 public sweepThreshold;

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

    function setSavingsWallet(address _newSavingsWallet) external onlyOwner {
        require(_newSavingsWallet != address(0), "Invalid savings wallet");
        address old = savingsWallet;
        savingsWallet = _newSavingsWallet;
        emit SavingsWalletUpdated(old, _newSavingsWallet);
    }

    function setSweepThreshold(uint256 _newThreshold) external onlyOwner {
        uint256 old = sweepThreshold;
        sweepThreshold = _newThreshold;
        emit SweepThresholdUpdated(old, _newThreshold);
    }

    function executeArbitrage(
        address _asset,
        uint256 _amount,
        address _routerA,
        address _routerB,
        address _tokenOut,
        uint256 _minOnChainProfit
    ) external onlyOwner {
        SwapLeg memory leg1 = SwapLeg({
            kind: DexKind.UniswapV2,
            router: _routerA,
            factory: address(0),
            feeOrTickSpacing: 0,
            stable: false
        });
        SwapLeg memory leg2 = SwapLeg({
            kind: DexKind.UniswapV2,
            router: _routerB,
            factory: address(0),
            feeOrTickSpacing: 0,
            stable: false
        });
        _launchFlashLoan(_asset, _amount, leg1, leg2, _tokenOut, _minOnChainProfit);
    }

    function executeArbitrageMulti(
        address _asset,
        uint256 _amount,
        SwapLeg calldata _leg1,
        SwapLeg calldata _leg2,
        address _tokenOut,
        uint256 _minOnChainProfit
    ) external onlyOwner {
        _launchFlashLoan(_asset, _amount, _leg1, _leg2, _tokenOut, _minOnChainProfit);
    }

    function executeArbitragePath(
        address _asset,
        uint256 _amount,
        SwapLeg[] calldata _legs,
        address[] calldata _pathTokens,
        uint256 _minOnChainProfit
    ) external onlyOwner {
        require(_legs.length >= 2, "Need >= 2 legs");
        require(_pathTokens.length == _legs.length + 1, "Invalid path length");
        require(_pathTokens[0] == _asset && _pathTokens[_legs.length] == _asset, "Path must close in asset");
        _launchFlashLoanPath(_asset, _amount, _legs, _pathTokens, _minOnChainProfit);
    }

    function _launchFlashLoan(
        address _asset,
        uint256 _amount,
        SwapLeg memory _leg1,
        SwapLeg memory _leg2,
        address _tokenOut,
        uint256 _minOnChainProfit
    ) internal {
        require(_tokenOut != address(0), "Invalid token");
        SwapLeg[] memory legs = new SwapLeg[](2);
        legs[0] = _leg1;
        legs[1] = _leg2;

        address[] memory pathTokens = new address[](3);
        pathTokens[0] = _asset;
        pathTokens[1] = _tokenOut;
        pathTokens[2] = _asset;

        _launchFlashLoanPath(_asset, _amount, legs, pathTokens, _minOnChainProfit);
    }

    function _launchFlashLoanPath(
        address _asset,
        uint256 _amount,
        SwapLeg[] memory _legs,
        address[] memory _pathTokens,
        uint256 _minOnChainProfit
    ) internal {
        require(_asset != address(0), "Invalid asset");
        require(_amount > 0, "Zero loan amount");
        for (uint256 i = 0; i < _legs.length; i++) {
            require(_legs[i].router != address(0), "Invalid router");
            require(_pathTokens[i + 1] != address(0), "Invalid path token");
        }

        IERC20[] memory tokens = new IERC20[](1);
        tokens[0] = IERC20(_asset);

        uint256[] memory amounts = new uint256[](1);
        amounts[0] = _amount;

        bytes memory userData = abi.encode(
            ArbParams({
                legs: _legs,
                pathTokens: _pathTokens,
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

        uint256 currentAmount = amount;
        for (uint256 i = 0; i < arb.legs.length; i++) {
            currentAmount = _executeSwap(
                arb.pathTokens[i],
                arb.pathTokens[i + 1],
                currentAmount,
                arb.legs[i]
            );
        }
        uint256 assetReceived = currentAmount;

        uint256 amountOwed = amount + fee;
        require(assetReceived >= amountOwed + arb.minOnChainProfit, "Unprofitable trade");

        uint256 netProfit = assetReceived - amountOwed;
        uint256 savingsShare = netProfit > sweepThreshold ? (netProfit / 2) : 0;
        uint256 operatingRetained = netProfit - savingsShare;

        if (savingsShare > 0) {
            asset.safeTransfer(savingsWallet, savingsShare);
        }

        asset.safeTransfer(address(vault), amountOwed);

        emit ArbitrageExecuted(
            address(asset),
            arb.pathTokens[1],
            amount,
            fee,
            netProfit,
            savingsShare,
            operatingRetained
        );
    }

    function _executeSwap(
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        SwapLeg memory leg
    ) internal returns (uint256 amountOut) {
        IERC20(tokenIn).forceApprove(leg.router, amountIn);

        if (leg.kind == DexKind.UniswapV2) {
            address[] memory path = new address[](2);
            path[0] = tokenIn;
            path[1] = tokenOut;
            uint256[] memory amounts = IUniswapV2Router(leg.router).swapExactTokensForTokens(
                amountIn,
                0,
                path,
                address(this),
                block.timestamp
            );
            return amounts[1];
        }

        if (leg.kind == DexKind.UniswapV3) {
            return IUniswapV3SwapRouter02(leg.router).exactInputSingle(
                IUniswapV3SwapRouter02.ExactInputSingleParams({
                    tokenIn: tokenIn,
                    tokenOut: tokenOut,
                    fee: uint24(uint256(int256(leg.feeOrTickSpacing))),
                    recipient: address(this),
                    amountIn: amountIn,
                    amountOutMinimum: 0,
                    sqrtPriceLimitX96: 0
                })
            );
        }

        if (leg.kind == DexKind.AerodromeV2) {
            IAerodromeRouter.Route[] memory routes = new IAerodromeRouter.Route[](1);
            routes[0] = IAerodromeRouter.Route({
                from: tokenIn,
                to: tokenOut,
                stable: leg.stable,
                factory: leg.factory
            });
            uint256[] memory amounts = IAerodromeRouter(leg.router).swapExactTokensForTokens(
                amountIn,
                0,
                routes,
                address(this),
                block.timestamp
            );
            return amounts[1];
        }

        return IAerodromeSlipstreamRouter(leg.router).exactInputSingle(
            IAerodromeSlipstreamRouter.ExactInputSingleParams({
                tokenIn: tokenIn,
                tokenOut: tokenOut,
                tickSpacing: leg.feeOrTickSpacing,
                recipient: address(this),
                deadline: block.timestamp,
                amountIn: amountIn,
                amountOutMinimum: 0,
                sqrtPriceLimitX96: 0
            })
        );
    }

    function withdraw(address _token) external onlyOwner {
        uint256 balance = IERC20(_token).balanceOf(address(this));
        require(balance > 0, "Zero balance");
        IERC20(_token).safeTransfer(owner, balance);
        emit Withdrawn(_token, owner, balance);
    }
}
