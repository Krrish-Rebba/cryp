// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import {Test} from "forge-std/Test.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {ERC20} from "@openzeppelin/contracts/token/ERC20/ERC20.sol";
import {FlashLoanArbitrage, IUniswapV2Router} from "../src/FlashLoanArbitrage.sol";
import {IPoolAddressesProvider} from "@aave/core-v3/contracts/interfaces/IPoolAddressesProvider.sol";

contract MockERC20 is ERC20 {
    constructor(string memory name_, string memory symbol_) ERC20(name_, symbol_) {}

    function mint(address to, uint256 amount) external {
        _mint(to, amount);
    }
}

contract MockRouter is IUniswapV2Router {
    // Exchange rate numerator/denominator in 1e18 precision: amountOut = amountIn * rate / 1e18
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
        require(path.length == 2, "Invalid path");
        IERC20(path[0]).transferFrom(msg.sender, address(this), amountIn);

        uint256 amountOut = (amountIn * rate) / 1e18;
        require(amountOut >= amountOutMin, "Slippage");

        // Mint output tokens in mock router for deterministic testing
        MockERC20(path[1]).mint(to, amountOut);

        amounts = new uint256[](2);
        amounts[0] = amountIn;
        amounts[1] = amountOut;
    }
}

contract MockAavePool {
    uint256 public constant PREMIUM_BPS = 5; // 0.05%

    function flashLoanSimple(
        address receiverAddress,
        address asset,
        uint256 amount,
        bytes calldata params,
        uint16
    ) external {
        uint256 premium = (amount * PREMIUM_BPS) / 10_000;
        MockERC20(asset).mint(receiverAddress, amount);

        bool ok = FlashLoanArbitrage(receiverAddress).executeOperation(
            asset,
            amount,
            premium,
            receiverAddress,
            params
        );
        require(ok, "executeOperation failed");

        IERC20(asset).transferFrom(receiverAddress, address(this), amount + premium);
    }
}

contract MockAddressesProvider {
    address public pool;

    constructor(address _pool) {
        pool = _pool;
    }

    function getPool() external view returns (address) {
        return pool;
    }
}

contract FlashLoanArbitrageTest is Test {
    MockERC20 public weth;
    MockERC20 public usdc;
    MockRouter public routerA;
    MockRouter public routerB;
    MockAavePool public pool;
    MockAddressesProvider public provider;
    FlashLoanArbitrage public arb;

    address public owner = address(this);
    address public savings = address(0xBEEF);
    address public attacker = address(0xBAD);

    function setUp() public {
        weth = new MockERC20("Wrapped Ether", "WETH");
        usdc = new MockERC20("USD Coin", "USDC");
        routerA = new MockRouter();
        routerB = new MockRouter();
        pool = new MockAavePool();
        provider = new MockAddressesProvider(address(pool));
        arb = new FlashLoanArbitrage(address(provider), savings);
    }

    function test_ExecuteArbitrage_SplitsNetProfit5050() public {
        // Borrow 1000 WETH, 0.05% fee = 0.5 WETH -> amountOwed = 1000.5 WETH
        // Router A: 1 WETH -> 1 USDC (1e18)
        // Router B: 1 USDC -> 1.002 WETH (1.002e18) => received = 1002 WETH
        // Net profit = 1002 - 1000.5 = 1.5 WETH
        // 50% to savings = 0.75 WETH, 50% retained in contract = 0.75 WETH
        routerA.setRate(1e18);
        routerB.setRate(1.002e18);

        uint256 loanAmount = 1000 ether;
        uint256 minProfit = 1 ether;

        arb.executeArbitrage(
            address(weth),
            loanAmount,
            address(routerA),
            address(routerB),
            address(usdc),
            minProfit
        );

        assertEq(weth.balanceOf(savings), 0.75 ether, "Savings should receive 50% of net profit");
        assertEq(weth.balanceOf(address(arb)), 0.75 ether, "Contract should retain 50% of net profit");
        assertEq(weth.balanceOf(address(pool)), 1000.5 ether, "Pool should be repaid principal + 0.05% fee");
    }

    function test_ExecuteArbitrage_RevertsWhenUnprofitable() public {
        // Router A: 1:1, Router B: 1:1 -> received 1000 WETH < 1000.5 WETH owed
        routerA.setRate(1e18);
        routerB.setRate(1e18);

        vm.expectRevert("Unprofitable trade");
        arb.executeArbitrage(
            address(weth),
            1000 ether,
            address(routerA),
            address(routerB),
            address(usdc),
            0
        );
    }

    function test_OnlyOwnerAndPoolAccessControl() public {
        vm.prank(attacker);
        vm.expectRevert("Not owner");
        arb.executeArbitrage(
            address(weth),
            10 ether,
            address(routerA),
            address(routerB),
            address(usdc),
            0
        );

        vm.prank(attacker);
        vm.expectRevert("Caller must be Pool");
        arb.executeOperation(address(weth), 10 ether, 0, address(arb), "");
    }

    function test_WithdrawAndSetSavingsWallet() public {
        weth.mint(address(arb), 5 ether);
        arb.withdraw(address(weth));
        assertEq(weth.balanceOf(owner), 5 ether);
        assertEq(weth.balanceOf(address(arb)), 0);

        address newSavings = address(0xCAFE);
        arb.setSavingsWallet(newSavings);
        assertEq(arb.savingsWallet(), newSavings);
    }
}
