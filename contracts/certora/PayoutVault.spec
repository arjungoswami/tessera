// Certora Verification Language (CVL 2) rules for PayoutVault.
// Run: certoraRun certora/PayoutVault.conf
// Unlike fuzzing/Halmos, these rules are checked over ALL reachable states
// and ALL inputs (with the token linked to MockUSDC).

using MockUSDC as usdc;

methods {
    function executed(bytes32) external returns (bool) envfree;
    function totalPaid() external returns (uint256) envfree;
    function spentToday() external returns (uint256) envfree;
    function dailyLimit() external returns (uint256) envfree;
    function paused() external returns (bool) envfree;
    function operator() external returns (address) envfree;
    function owner() external returns (address) envfree;
    function usdc.balanceOf(address) external returns (uint256) envfree;
}

/// Exactly-once: a message ID that has been executed can never be paid again.
rule payoutIsIdempotent(env e, bytes32 id, address to, uint256 amount) {
    require executed(id);
    payout@withrevert(e, id, to, amount);
    assert lastReverted, "executed message ID was paid again";
}

/// Once executed, always executed: no function can clear the flag.
rule executedIsPermanent(env e, method f, calldataarg args, bytes32 id) {
    require executed(id);
    f(e, args);
    assert executed(id);
}

/// Only the operator can make a payout succeed.
rule onlyOperatorPays(env e, bytes32 id, address to, uint256 amount) {
    payout(e, id, to, amount);
    assert e.msg.sender == operator();
}

/// Nothing is paid while paused.
rule pausedBlocksPayout(env e, bytes32 id, address to, uint256 amount) {
    require paused();
    payout@withrevert(e, id, to, amount);
    assert lastReverted;
}

/// A successful payout moves exactly `amount` and records it.
rule payoutConservation(env e, bytes32 id, address to, uint256 amount) {
    require to != currentContract;
    uint256 vaultBefore = usdc.balanceOf(currentContract);
    uint256 paidBefore = totalPaid();
    payout(e, id, to, amount);
    assert to_mathint(usdc.balanceOf(currentContract)) == vaultBefore - amount;
    assert to_mathint(totalPaid()) == paidBefore + amount;
    assert executed(id);
}

/// Only `payout` can change totalPaid, and it never decreases.
rule totalPaidOnlyGrowsViaPayout(env e, method f, calldataarg args) {
    uint256 before = totalPaid();
    f(e, args);
    assert totalPaid() >= before;
    assert totalPaid() != before => f.selector == sig:payout(bytes32, address, uint256).selector;
}

/// A successful payout never leaves today's spend above the limit.
rule payoutRespectsDailyLimit(env e, bytes32 id, address to, uint256 amount) {
    payout(e, id, to, amount);
    assert spentToday() <= dailyLimit();
}

/// Only the owner can lift a pause (the guardian can pause but not unpause).
rule onlyOwnerUnpauses(env e, method f, calldataarg args) {
    require paused();
    f(e, args);
    assert !paused() => e.msg.sender == owner();
}

/// Only the owner can change the operator.
rule onlyOwnerSetsOperator(env e, method f, calldataarg args) {
    address before = operator();
    f(e, args);
    assert operator() != before => e.msg.sender == owner();
}
