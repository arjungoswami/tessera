// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import {Test} from "forge-std/Test.sol";
import {PayoutVault} from "../src/PayoutVault.sol";
import {IERC20} from "../src/interfaces/IERC20.sol";
import {MockUSDC} from "./mocks/MockUSDC.sol";
import {FalseToken} from "./mocks/FalseToken.sol";

/// Unit and fuzz tests. Fuzz tests (`testFuzz_*`) run 1000 random inputs each.
contract PayoutVaultTest is Test {
    MockUSDC usdc;
    PayoutVault vault;

    address owner = makeAddr("owner");
    address operator = makeAddr("operator");
    address guardian = makeAddr("guardian");
    uint256 constant LIMIT = 1_000_000e6; // 1M USDC per day
    uint256 constant FUNDING = 10_000_000e6;

    function setUp() public {
        vm.warp(1_750_000_000);
        usdc = new MockUSDC();
        vault = new PayoutVault(IERC20(address(usdc)), owner, operator, guardian, LIMIT);
        usdc.mint(address(vault), FUNDING);
    }

    function _validRecipient(address to) internal view returns (bool) {
        return to != address(0) && to != address(vault) && to != address(usdc);
    }

    // ---- exactly-once ----

    function testFuzz_payoutExactlyOnce(bytes32 id, address to, uint256 amount) public {
        vm.assume(_validRecipient(to));
        amount = bound(amount, 1, LIMIT / 2);

        vm.prank(operator);
        vault.payout(id, to, amount);
        assertEq(usdc.balanceOf(to), amount);
        assertTrue(vault.executed(id));

        // Retry with the same message ID (e.g. after a crash) must not pay again,
        // even with different recipient/amount.
        vm.prank(operator);
        vm.expectRevert(abi.encodeWithSelector(PayoutVault.AlreadyExecuted.selector, id));
        vault.payout(id, to, amount);
        assertEq(usdc.balanceOf(to), amount);
    }

    // ---- access control ----

    function testFuzz_onlyOperatorCanPay(address caller, bytes32 id) public {
        vm.assume(caller != operator);
        vm.prank(caller);
        vm.expectRevert(PayoutVault.NotOperator.selector);
        vault.payout(id, address(0xBEEF), 1);
    }

    function testFuzz_onlyOwnerConfigures(address caller) public {
        vm.assume(caller != owner);
        vm.startPrank(caller);
        vm.expectRevert(PayoutVault.NotOwner.selector);
        vault.setDailyLimit(1);
        vm.expectRevert(PayoutVault.NotOwner.selector);
        vault.setOperator(caller);
        vm.expectRevert(PayoutVault.NotOwner.selector);
        vault.unpause();
        vm.stopPrank();
    }

    // ---- pause ----

    function test_guardianPausesOnlyOwnerUnpauses() public {
        vm.prank(guardian);
        vault.pause();

        vm.prank(operator);
        vm.expectRevert(PayoutVault.IsPaused.selector);
        vault.payout(keccak256("p1"), address(0xBEEF), 1);

        vm.prank(guardian);
        vm.expectRevert(PayoutVault.NotOwner.selector);
        vault.unpause();

        vm.prank(owner);
        vault.unpause();
        vm.prank(operator);
        vault.payout(keccak256("p1"), address(0xBEEF), 1);
    }

    // ---- daily limit ----

    function testFuzz_dailyLimitHolds(uint256 a, uint256 b) public {
        a = bound(a, 1, LIMIT);
        b = bound(b, 1, LIMIT);
        vm.startPrank(operator);
        vault.payout(keccak256("a"), address(0xA), a);
        if (a + b > LIMIT) {
            vm.expectRevert(abi.encodeWithSelector(PayoutVault.DailyLimitExceeded.selector, b, LIMIT - a));
        }
        vault.payout(keccak256("b"), address(0xB), b);
        vm.stopPrank();
        assertLe(vault.spentToday(), LIMIT);
    }

    function test_limitResetsNextDay() public {
        vm.startPrank(operator);
        vault.payout(keccak256("a"), address(0xA), LIMIT);
        vm.expectRevert(abi.encodeWithSelector(PayoutVault.DailyLimitExceeded.selector, 1, 0));
        vault.payout(keccak256("b"), address(0xB), 1);

        vm.warp(block.timestamp + 1 days);
        vault.payout(keccak256("b"), address(0xB), 1);
        vm.stopPrank();
        assertEq(vault.spentToday(), 1);
    }

    function test_loweringLimitBelowSpentDoesNotUnderflow() public {
        vm.prank(operator);
        vault.payout(keccak256("a"), address(0xA), 500e6);
        vm.prank(owner);
        vault.setDailyLimit(100e6);
        assertEq(vault.remainingToday(), 0);
        vm.prank(operator);
        vm.expectRevert(abi.encodeWithSelector(PayoutVault.DailyLimitExceeded.selector, 1, 0));
        vault.payout(keccak256("b"), address(0xB), 1);
    }

    // ---- input validation ----

    function test_rejectsZeroAmountAndZeroAddress() public {
        vm.startPrank(operator);
        vm.expectRevert(PayoutVault.ZeroAmount.selector);
        vault.payout(keccak256("a"), address(0xA), 0);
        vm.expectRevert(PayoutVault.ZeroAddress.selector);
        vault.payout(keccak256("a"), address(0), 1);
        vm.stopPrank();
        assertFalse(vault.executed(keccak256("a")), "failed payout must not burn the message ID");
    }

    // ---- conservation ----

    function testFuzz_conservation(uint256 amount) public {
        amount = bound(amount, 1, LIMIT);
        uint256 before = usdc.balanceOf(address(vault));
        vm.prank(operator);
        vault.payout(keccak256("x"), address(0xC), amount);
        assertEq(before - usdc.balanceOf(address(vault)), amount);
        assertEq(vault.totalPaid(), amount);
    }

    // ---- ownership and administration ----

    function test_ownershipMovesInTwoSteps() public {
        address next = makeAddr("next");
        vm.prank(owner);
        vault.transferOwnership(next);
        assertEq(vault.owner(), owner, "nothing changes until the new owner accepts");
        assertEq(vault.pendingOwner(), next);

        vm.prank(makeAddr("stranger"));
        vm.expectRevert(PayoutVault.NotPendingOwner.selector);
        vault.acceptOwnership();

        vm.prank(next);
        vault.acceptOwnership();
        assertEq(vault.owner(), next);
        assertEq(vault.pendingOwner(), address(0));

        // The old owner has no powers left.
        vm.prank(owner);
        vm.expectRevert(PayoutVault.NotOwner.selector);
        vault.setDailyLimit(1);
    }

    function testFuzz_onlyOwnerAdministers(address caller) public {
        vm.assume(caller != owner);
        vm.startPrank(caller);
        vm.expectRevert(PayoutVault.NotOwner.selector);
        vault.transferOwnership(caller);
        vm.expectRevert(PayoutVault.NotOwner.selector);
        vault.setGuardian(caller);
        vm.expectRevert(PayoutVault.NotOwner.selector);
        vault.setDailyLimit(type(uint256).max);
        vm.expectRevert(PayoutVault.NotOwner.selector);
        vault.setOperator(caller);
        vm.stopPrank();
    }

    function testFuzz_onlyGuardianOrOwnerPauses(address caller) public {
        vm.assume(caller != owner && caller != guardian);
        vm.prank(caller);
        vm.expectRevert(PayoutVault.NotGuardianOrOwner.selector);
        vault.pause();
        assertFalse(vault.paused());
    }

    // ---- recipients and token ----

    function test_refusesVaultAndTokenAsRecipient() public {
        vm.startPrank(operator);
        vm.expectRevert(PayoutVault.InvalidRecipient.selector);
        vault.payout(keccak256("v"), address(vault), 1);
        vm.expectRevert(PayoutVault.InvalidRecipient.selector);
        vault.payout(keccak256("t"), address(usdc), 1);
        vm.stopPrank();
        assertEq(vault.totalPaid(), 0);
    }

    function test_constructorRefusesTokenWithoutCode() public {
        vm.expectRevert(PayoutVault.NotAContract.selector);
        new PayoutVault(IERC20(makeAddr("not-a-token")), owner, operator, guardian, LIMIT);
    }

    function test_tokenReturningFalseIsAFailedPayout() public {
        FalseToken bad = new FalseToken();
        PayoutVault v = new PayoutVault(IERC20(address(bad)), owner, operator, guardian, LIMIT);
        vm.prank(operator);
        vm.expectRevert(PayoutVault.TransferFailed.selector);
        v.payout(keccak256("x"), address(0xBEEF), 1);
        assertFalse(v.executed(keccak256("x")), "a failed payout must not use up the message ID");
        assertEq(v.totalPaid(), 0);
    }

    // ---- the daily window is a calendar day ----

    function test_limitIsPerCalendarDay() public {
        uint256 dayStart = (block.timestamp / 1 days + 1) * 1 days;
        vm.warp(dayStart + 1);
        vm.prank(operator);
        vault.payout(keccak256("morning"), address(0xA), LIMIT);
        // Late the same day: still over the limit.
        vm.warp(dayStart + 1 days - 1);
        vm.prank(operator);
        vm.expectRevert(abi.encodeWithSelector(PayoutVault.DailyLimitExceeded.selector, 1, 0));
        vault.payout(keccak256("evening"), address(0xA), 1);
        // The next day the limit is available again.
        vm.warp(dayStart + 1 days);
        vm.prank(operator);
        vault.payout(keccak256("next day"), address(0xA), 1);
    }
}
