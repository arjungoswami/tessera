// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import {Script, console} from "forge-std/Script.sol";
import {PayoutVault} from "../src/PayoutVault.sol";
import {IERC20} from "../src/interfaces/IERC20.sol";
import {MockUSDC} from "../test/mocks/MockUSDC.sol";

/// Deploy PayoutVault against an existing USDC (Base Sepolia).
///
///   USDC=0x036CbD53842c5426634e7929541eC2318f3dCF7e OWNER=0x.. OPERATOR=0x.. GUARDIAN=0x.. \
///   DAILY_LIMIT=1000000000000 forge script script/Deploy.s.sol:Deploy \
///     --rpc-url base_sepolia --broadcast --private-key $DEPLOYER_KEY
///
/// Then fund the vault with testnet USDC from Circle's faucet and record the
/// float in the ledger (POST /internal/treasury/usdc).
contract Deploy is Script {
    function run() external returns (PayoutVault vault) {
        address usdc = vm.envAddress("USDC");
        address owner = vm.envAddress("OWNER");
        address operator = vm.envAddress("OPERATOR");
        address guardian = vm.envAddress("GUARDIAN");
        uint256 dailyLimit = vm.envUint("DAILY_LIMIT");
        // Refuse settings that are almost certainly mistakes.
        require(
            block.chainid == 84532 || vm.envOr("ALLOW_ANY_CHAIN", false), "not Base Sepolia (set ALLOW_ANY_CHAIN=true)"
        );
        require(usdc.code.length > 0, "USDC has no code on this chain");
        (bool ok, bytes memory ret) = usdc.staticcall(abi.encodeWithSignature("decimals()"));
        require(ok && ret.length == 32 && abi.decode(ret, (uint8)) == 6, "token does not have 6 decimals");
        require(owner != address(0) && operator != address(0) && guardian != address(0), "zero role address");
        require(owner != operator && operator != guardian && owner != guardian, "roles must be different keys");
        require(dailyLimit > 0, "daily limit must be positive");
        vm.startBroadcast();
        vault = new PayoutVault(IERC20(usdc), owner, operator, guardian, dailyLimit);
        vm.stopBroadcast();
        console.log("PayoutVault", address(vault));
    }
}

/// Local devnet (anvil): a mock USDC, a funded vault, and anvil's well-known
/// accounts as owner (0), operator (1) and guardian (2).
///
///   forge script script/Deploy.s.sol:DeployLocal --rpc-url http://127.0.0.1:8545 --broadcast \
///     --private-key 0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80
contract DeployLocal is Script {
    address constant OPERATOR = 0x70997970C51812dc3A010C7d01b50e0d17dc79C8;
    address constant GUARDIAN = 0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC;

    function run() external returns (PayoutVault vault, MockUSDC usdc) {
        uint256 funding = vm.envOr("FUNDING", uint256(1_000_000e6));
        vm.startBroadcast();
        usdc = new MockUSDC();
        vault = new PayoutVault(IERC20(address(usdc)), msg.sender, OPERATOR, GUARDIAN, 1_000_000e6);
        usdc.mint(address(vault), funding);
        vm.stopBroadcast();
        console.log("MockUSDC", address(usdc));
        console.log("PayoutVault", address(vault));
    }
}
