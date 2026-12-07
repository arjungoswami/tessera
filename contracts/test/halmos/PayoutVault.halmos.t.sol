// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import {Test} from "forge-std/Test.sol";
import {PayoutVault} from "../../src/PayoutVault.sol";
import {IERC20} from "../../src/interfaces/IERC20.sol";
import {MockUSDC} from "../mocks/MockUSDC.sol";

/// Symbolic tests for Halmos (`halmos --contract PayoutVaultSymbolicTest`).
/// Unlike fuzzing, Halmos explores *all* values of the `check_*` arguments,
/// so a passing check is a proof for this bounded scenario, not a sample.
contract PayoutVaultSymbolicTest is Test {
    MockUSDC usdc;
    PayoutVault vault;
    address constant OWNER = address(0x1001);
    address constant OPERATOR = address(0x1002);
    address constant GUARDIAN = address(0x1003);
    uint256 constant LIMIT = 1_000_000e6;
    uint256 constant FUNDING = 10_000_000e6;

    function setUp() public {
        usdc = new MockUSDC();
        vault = new PayoutVault(IERC20(address(usdc)), OWNER, OPERATOR, GUARDIAN, LIMIT);
        usdc.mint(address(vault), FUNDING);
    }

    function _pay(address caller, bytes32 id, address to, uint256 amount) internal returns (bool ok) {
        vm.prank(caller);
        (ok,) = address(vault).call(abi.encodeCall(PayoutVault.payout, (id, to, amount)));
    }

    /// For ALL ids, recipients and amounts: a second payout with the same id fails.
    function check_noDoublePayout(bytes32 id, address to1, uint256 a1, address to2, uint256 a2) public {
        vm.assume(_pay(OPERATOR, id, to1, a1));
        assert(!_pay(OPERATOR, id, to2, a2));
    }

    /// For ALL callers other than the operator: payout fails.
    function check_onlyOperator(address caller, bytes32 id, address to, uint256 amount) public {
        vm.assume(caller != OPERATOR);
        assert(!_pay(caller, id, to, amount));
    }

    /// A successful payout moves exactly `amount` out of the vault and never
    /// pushes today's spend over the limit.
    function check_conservationAndLimit(bytes32 id, address to, uint256 amount) public {
        vm.assume(to != address(vault));
        uint256 before = usdc.balanceOf(address(vault));
        if (_pay(OPERATOR, id, to, amount)) {
            assert(before - usdc.balanceOf(address(vault)) == amount);
            assert(vault.totalPaid() == amount);
            assert(vault.spentToday() <= LIMIT);
        } else {
            assert(usdc.balanceOf(address(vault)) == before);
        }
    }

    /// The daily limit is a per-day cap, not a lifetime cap: after any first-day
    /// payout, every in-limit payout on the next day succeeds.
    function check_limitResetsNextDay(uint256 a, uint256 b) public {
        vm.assume(_pay(OPERATOR, keccak256("day1"), address(0xA), a));
        vm.warp(block.timestamp + 1 days);
        vm.assume(b > 0 && b <= LIMIT);
        assert(_pay(OPERATOR, keccak256("day2"), address(0xB), b));
    }

    /// For ALL callers other than the owner: unpause fails, so a guardian (or a
    /// compromised operator) cannot undo an emergency pause.
    function check_onlyOwnerUnpauses(address caller) public {
        vm.assume(caller != OWNER);
        vm.prank(GUARDIAN);
        vault.pause();
        vm.prank(caller);
        (bool ok,) = address(vault).call(abi.encodeCall(PayoutVault.unpause, ()));
        assert(!ok);
        assert(vault.paused());
    }

    /// While paused, nothing can be paid.
    function check_pausedBlocks(bytes32 id, address to, uint256 amount) public {
        vm.prank(GUARDIAN);
        vault.pause();
        assert(!_pay(OPERATOR, id, to, amount));
    }

    /// For ALL callers other than the proposed owner: accepting ownership fails,
    /// and proposing a new owner alone changes nothing.
    function check_ownershipNeedsAcceptance(address next, address caller) public {
        vm.assume(next != address(0) && caller != next);
        vm.prank(OWNER);
        vault.transferOwnership(next);
        assert(vault.owner() == OWNER);
        vm.prank(caller);
        (bool ok,) = address(vault).call(abi.encodeCall(PayoutVault.acceptOwnership, ()));
        assert(!ok);
        assert(vault.owner() == OWNER);
    }
}
