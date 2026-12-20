// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import {Script} from "forge-std/Script.sol";
import {FlashArbExecutor} from "../src/FlashArbExecutor.sol";

/**
 * @notice Deploys FlashArbExecutor and whitelists Base DEX routers.
 *         Usage: forge script script/DeployFlashArbExecutor.s.sol --rpc-url $RPC_URL --broadcast
 */
contract DeployFlashArbExecutor is Script {
    address constant BALANCER_VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address constant UNISWAP_V2_ROUTER = 0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24;
    address constant BASESWAP_ROUTER = 0x327Df1E6de05895d2ab08513aaDD9313Fe505d86;
    address constant UNISWAP_V3_ROUTER = 0x2626664c2603336E57B271c5C0b26F421741e481;
    address constant AERODROME_V2_ROUTER = 0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43;
    address constant AERO_CL_ROUTER = 0xBE6D8f0d05cC4be24d5167a3eF062215bE6D18a5;

    function run() external returns (FlashArbExecutor executor) {
        address savings = vm.envOr("SAVINGS_WALLET", msg.sender);
        uint256 sweepThreshold = vm.envOr("SWEEP_THRESHOLD_WEI", uint256(0.0005 ether));

        vm.startBroadcast();
        executor = new FlashArbExecutor(BALANCER_VAULT, savings, sweepThreshold);
        executor.setApprovedRouter(UNISWAP_V2_ROUTER, true);
        executor.setApprovedRouter(BASESWAP_ROUTER, true);
        executor.setApprovedRouter(UNISWAP_V3_ROUTER, true);
        executor.setApprovedRouter(AERODROME_V2_ROUTER, true);
        executor.setApprovedRouter(AERO_CL_ROUTER, true);
        vm.stopBroadcast();
    }
}
