// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import {Test} from "forge-std/Test.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {ERC20} from "@openzeppelin/contracts/token/ERC20/ERC20.sol";
import {FlashArbExecutor, IBalancerVault, IFlashLoanRecipient, IUniswapV2Router} from "../src/FlashArbExecutor.sol";

contract MockToken is ERC20 {
    constructor(string memory n, string memory s) ERC20(n, s) {}

    function mint(address to, uint256 amount) external {
        _mint(to, amount);
    }
}

contract MockDexRouter is IUniswapV2Router {
    uint256 public rate = 1e18;

    function setRate(uint256 _rate) external {
        rate = _rate;
    }

    function swapExactTokensForTokens(
        uint256 amountIn,
        uint256 amountOutMin,
        address[] calldata path,
        address to,
        uint256
    ) external override returns (uint256[] memory amounts) {
        IERC20(path[0]).transferFrom(msg.sender, address(this), amountIn);
        uint256 amountOut = (amountIn * rate) / 1e18;
        require(amountOut >= amountOutMin, "Slippage");
        MockToken(path[1]).mint(to, amountOut);

        amounts = new uint256[](2);
        amounts[0] = amountIn;
        amounts[1] = amountOut;
    }
}

contract MockBalancerVault is IBalancerVault {
    uint256 public feeBps;

    function setFeeBps(uint256 _feeBps) external {
        feeBps = _feeBps;
    }

    function flashLoan(
        address recipient,
        IERC20[] memory tokens,
        uint256[] memory amounts,
        bytes memory userData
    ) external override {
        uint256 preBalance = tokens[0].balanceOf(address(this));
        MockToken(address(tokens[0])).mint(recipient, amounts[0]);

        uint256[] memory fees = new uint256[](1);
        fees[0] = (amounts[0] * feeBps) / 10_000;

        IFlashLoanRecipient(recipient).receiveFlashLoan(tokens, amounts, fees, userData);

        uint256 postBalance = tokens[0].balanceOf(address(this));
        require(postBalance >= preBalance + amounts[0] + fees[0], "Balancer loan unpaid");
    }
}

contract FlashArbExecutorTest is Test {
    MockToken public weth;
    MockToken public usdc;
    MockDexRouter public routerA;
    MockDexRouter public routerB;
    MockBalancerVault public vault;
    FlashArbExecutor public executor;

    address public savings = address(0xBEEF);
    address public attacker = address(0xBAD);

    function setUp() public {
        weth = new MockToken("Wrapped Ether", "WETH");
        usdc = new MockToken("USD Coin", "USDC");
        routerA = new MockDexRouter();
        routerB = new MockDexRouter();
        vault = new MockBalancerVault();
        executor = new FlashArbExecutor(address(vault), savings, 1.5 ether);
        executor.setApprovedRouter(address(routerA), true);
        executor.setApprovedRouter(address(routerB), true);
    }

    function test_BalancerZeroFeeArbitrage_Splits5050() public {
        routerA.setRate(1e18);
        routerB.setRate(1.002e18); // +0.2% spread, 0% flash loan fee -> 2 WETH profit on 1000 WETH

        executor.executeArbitrage(
            address(weth),
            1000 ether,
            address(routerA),
            address(routerB),
            address(usdc),
            1 ether
        );

        // 2 ether > 1.5 ether sweepThreshold -> 50/50 split
        assertEq(weth.balanceOf(savings), 1 ether);
        assertEq(weth.balanceOf(address(executor)), 1 ether);
        assertEq(weth.balanceOf(address(vault)), 1000 ether);
    }

    function test_Retains100PctBelowSweepThreshold() public {
        routerA.setRate(1e18);
        routerB.setRate(1.001e18); // +0.1% spread -> 1 ether <= 1.5 ether sweepThreshold

        executor.executeArbitrage(
            address(weth),
            1000 ether,
            address(routerA),
            address(routerB),
            address(usdc),
            0.5 ether
        );

        assertEq(weth.balanceOf(savings), 0);
        assertEq(weth.balanceOf(address(executor)), 1 ether);
    }

    function test_RevertsWhenSpreadBelowMinProfit() public {
        routerA.setRate(1e18);
        routerB.setRate(1e18);

        vm.expectRevert("Unprofitable trade");
        executor.executeArbitrage(
            address(weth),
            1000 ether,
            address(routerA),
            address(routerB),
            address(usdc),
            1
        );
    }

    function test_OnlyOwnerAndVaultGuards() public {
        vm.prank(attacker);
        vm.expectRevert("Not owner");
        executor.executeArbitrage(address(weth), 1 ether, address(routerA), address(routerB), address(usdc), 0);

        IERC20[] memory t = new IERC20[](1);
        uint256[] memory a = new uint256[](1);
        uint256[] memory f = new uint256[](1);
        vm.prank(attacker);
        vm.expectRevert("Caller must be Balancer Vault");
        executor.receiveFlashLoan(t, a, f, "");
    }

    function test_AttackerCannotDrainViaVaultFlashLoanWithFakeRouter() public {
        // Seed executor with retained profit that attacker tries to steal
        weth.mint(address(executor), 5 ether);

        FlashArbExecutor.SwapLeg memory fakeLeg = FlashArbExecutor.SwapLeg({
            kind: FlashArbExecutor.DexKind.UniswapV2,
            router: address(routerA),
            factory: address(0),
            feeOrTickSpacing: 0,
            stable: false
        });

        bytes memory evilUserData = abi.encode(
            FlashArbExecutor.ArbParams({
                leg1: fakeLeg,
                leg2: fakeLeg,
                tokenOut: address(usdc),
                minOnChainProfit: 0
            })
        );

        IERC20[] memory t = new IERC20[](1);
        t[0] = IERC20(address(weth));
        uint256[] memory a = new uint256[](1);
        a[0] = 1 ether;

        vm.prank(attacker);
        vm.expectRevert("No active flash loan");
        vault.flashLoan(address(executor), t, a, evilUserData);

        assertEq(weth.balanceOf(address(executor)), 5 ether);
    }

    function test_UnapprovedRouterReverts() public {
        MockDexRouter unapproved = new MockDexRouter();
        vm.expectRevert("Router not approved");
        executor.executeArbitrage(
            address(weth),
            10 ether,
            address(unapproved),
            address(routerB),
            address(usdc),
            0
        );
    }

    function test_NonZeroFlashFee_MinOnChainProfitNotDoubleCounted() public {
        vault.setFeeBps(5); // 0.05% = 0.5 ether on 1000 ether
        routerA.setRate(1e18);
        // Output = 1002 ether: amount (1000) + fee (0.5) + minOnChainProfit (1.5) = 1002 ether
        routerB.setRate(1.002e18);

        executor.executeArbitrage(
            address(weth),
            1000 ether,
            address(routerA),
            address(routerB),
            address(usdc),
            1.5 ether
        );
        // Post-fee netProfit == 1.5 ether (== sweepThreshold, so 0 swept to savings)
        assertEq(weth.balanceOf(address(executor)), 1.5 ether);

        // Output = 1001.9 ether < amount (1000) + fee (0.5) + minOnChainProfit (1.5) -> reverts
        routerB.setRate(1.0019e18);
        vm.expectRevert("Unprofitable trade");
        executor.executeArbitrage(
            address(weth),
            1000 ether,
            address(routerA),
            address(routerB),
            address(usdc),
            1.5 ether
        );
    }
}
