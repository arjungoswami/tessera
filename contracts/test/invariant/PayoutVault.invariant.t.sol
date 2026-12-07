// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import {Test} from "forge-std/Test.sol";
import {PayoutVault} from "../../src/PayoutVault.sol";
import {IERC20} from "../../src/interfaces/IERC20.sol";
import {MockUSDC} from "../mocks/MockUSDC.sol";

/// Drives random sequences of calls against the vault and records what
/// actually happened in "ghost" variables the invariants check against.
contract Handler is Test {
    PayoutVault public vault;
    MockUSDC public usdc;
    address public owner;
    address public operator;
    address public guardian;

    bytes32[] public idsUsed;
    mapping(bytes32 => uint256) public timesPaid;
    uint256 public ghostPaid;
    uint256 public ghostMaxSpentToday;
    uint256 public successfulPayouts;
    uint256 public rejectedReplays;

    constructor(PayoutVault v, MockUSDC u, address o, address op, address g) {
        vault = v;
        usdc = u;
        owner = o;
        operator = op;
        guardian = g;
    }

    /// Payout with either a fresh ID or a previously used one (to attack exactly-once).
    function payout(uint256 idSeed, bool reuse, address to, uint256 amount) external {
        if (to == address(0) || to == address(vault) || to == address(usdc)) to = address(0xBEEF);
        amount = bound(amount, 1, 300_000e6);
        bytes32 id = (reuse && idsUsed.length > 0)
            ? idsUsed[idSeed % idsUsed.length]
            : keccak256(abi.encode(idSeed, idsUsed.length));

        bool replay = timesPaid[id] > 0;
        uint256 before = usdc.balanceOf(address(vault));
        vm.prank(operator);
        try vault.payout(id, to, amount) {
            uint256 paid = before - usdc.balanceOf(address(vault));
            timesPaid[id] += 1;
            ghostPaid += paid;
            idsUsed.push(id);
            successfulPayouts += 1;
        } catch {
            if (replay) rejectedReplays += 1;
        }
        if (vault.spentToday() > ghostMaxSpentToday) ghostMaxSpentToday = vault.spentToday();
    }

    /// Pay once, then try the same message ID again with a different recipient
    /// and amount. Makes sure every run really attacks exactly-once.
    function replay(uint256 seed, uint256 amount) external {
        if (vault.paused()) {
            vm.prank(owner);
            vault.unpause();
        }
        bytes32 id = keccak256(abi.encode("replay", seed, idsUsed.length));
        if (timesPaid[id] == 0) {
            vm.prank(operator);
            try vault.payout(id, address(0xCAFE), 1) {
                timesPaid[id] += 1;
                ghostPaid += 1;
                idsUsed.push(id);
                successfulPayouts += 1;
            } catch {
                return; // e.g. today's limit is used up
            }
        }
        uint256 before = usdc.balanceOf(address(vault));
        vm.prank(operator);
        try vault.payout(id, address(0xD00D), bound(amount, 1, 1e12)) {
            timesPaid[id] += 1;
            ghostPaid += before - usdc.balanceOf(address(vault));
        } catch {
            rejectedReplays += 1;
        }
    }

    function payoutFromStranger(address caller, bytes32 id, uint256 amount) external {
        if (caller == operator) return;
        vm.prank(caller);
        try vault.payout(id, address(0xBEEF), bound(amount, 1, 1e12)) {
            timesPaid[keccak256("UNAUTHORIZED")] += 1;
        } catch {}
    }

    function pause() external {
        vm.prank(guardian);
        vault.pause();
    }

    function unpause() external {
        vm.prank(owner);
        vault.unpause();
    }

    function warp(uint256 secs) external {
        vm.warp(block.timestamp + bound(secs, 1, 2 days));
    }

    function idCount() external view returns (uint256) {
        return idsUsed.length;
    }
}

contract PayoutVaultInvariantTest is Test {
    MockUSDC usdc;
    PayoutVault vault;
    Handler handler;
    uint256 constant FUNDING = 100_000_000e6;
    uint256 constant LIMIT = 1_000_000e6;

    function setUp() public {
        vm.warp(1_750_000_000);
        address owner = makeAddr("owner");
        address operator = makeAddr("operator");
        address guardian = makeAddr("guardian");
        usdc = new MockUSDC();
        vault = new PayoutVault(IERC20(address(usdc)), owner, operator, guardian, LIMIT);
        usdc.mint(address(vault), FUNDING);
        handler = new Handler(vault, usdc, owner, operator, guardian);
        targetContract(address(handler));
    }

    /// Money is conserved: vault balance + everything paid out == initial funding.
    function invariant_conservation() public view {
        assertEq(usdc.balanceOf(address(vault)) + vault.totalPaid(), FUNDING);
        assertEq(vault.totalPaid(), handler.ghostPaid());
    }

    /// No message ID ever paid more than once.
    function invariant_exactlyOnce() public view {
        uint256 n = handler.idCount();
        for (uint256 i = 0; i < n; i++) {
            assertLe(handler.timesPaid(handler.idsUsed(i)), 1);
        }
    }

    /// Nobody but the operator ever got a payout through.
    function invariant_noUnauthorizedPayout() public view {
        assertEq(handler.timesPaid(keccak256("UNAUTHORIZED")), 0);
    }

    /// Daily outflow never exceeded the limit (limit is constant in this campaign).
    function invariant_dailyLimit() public view {
        assertLe(handler.ghostMaxSpentToday(), LIMIT);
    }

    /// Guard against a vacuous pass: the campaign must actually have paid out
    /// and actually have attacked exactly-once with replayed message IDs.
    function afterInvariant() public view {
        assertGt(handler.successfulPayouts(), 0, "no payout ever succeeded");
        assertGt(handler.rejectedReplays(), 0, "no replay was ever attempted");
    }
}
