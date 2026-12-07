// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import {IERC20} from "./interfaces/IERC20.sol";

/// @title PayoutVault
/// @notice Holds treasury USDC and releases it only through `payout`.
///
/// Guarantees (tested with fuzzing and stated as formal properties):
///  1. Exactly-once: each off-chain `messageId` can be paid at most once, ever.
///     The off-chain core derives `messageId = keccak256(paymentMessageId)`, so
///     a resend after a crash or timeout can never pay twice. This is the
///     on-chain counterpart of the core's idempotency rules.
///  2. Only the operator can pay out, and nothing can be paid while paused.
///  3. Outflow within one UTC calendar day never exceeds `dailyLimit`. This caps
///     the damage if the operator key is stolen. Because the window resets at
///     midnight UTC, up to twice the limit can leave across a midnight boundary.
///  4. Conservation: the vault's balance only decreases through `payout`, by
///     exactly the amount paid, and `totalPaid` tracks every outflow.
///
/// Roles: `owner` (configuration; should be a multisig such as a Safe),
/// `operator` (the payment service's signer, ideally kept in an HSM or MPC
/// service), `guardian` (can pause, cannot unpause). Pausing is quick and
/// cheap; unpausing needs the owner. Ownership moves in two steps: the current
/// owner proposes a new owner, and the new owner must accept, so a mistyped
/// address can never take control.
contract PayoutVault {
    IERC20 public immutable token;

    address public owner;
    address public pendingOwner;
    address public operator;
    address public guardian;
    bool public paused;

    uint256 public dailyLimit;
    uint256 public currentDay;
    uint256 public spentToday;
    uint256 public totalPaid;

    mapping(bytes32 messageId => bool) public executed;

    event Payout(bytes32 indexed messageId, address indexed to, uint256 amount);
    event Paused(address indexed by);
    event Unpaused(address indexed by);
    event OperatorSet(address indexed operator);
    event GuardianSet(address indexed guardian);
    event DailyLimitSet(uint256 limit);
    event OwnershipTransferStarted(address indexed from, address indexed to);
    event OwnershipTransferred(address indexed from, address indexed to);

    error NotOwner();
    error NotOperator();
    error NotGuardianOrOwner();
    error IsPaused();
    error AlreadyExecuted(bytes32 messageId);
    error ZeroAddress();
    error ZeroAmount();
    error DailyLimitExceeded(uint256 requested, uint256 remaining);
    error TransferFailed();
    error InvalidRecipient();
    error NotPendingOwner();
    error NotAContract();

    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner();
        _;
    }

    modifier onlyOperator() {
        if (msg.sender != operator) revert NotOperator();
        _;
    }

    modifier whenNotPaused() {
        if (paused) revert IsPaused();
        _;
    }

    constructor(IERC20 token_, address owner_, address operator_, address guardian_, uint256 dailyLimit_) {
        if (address(token_) == address(0) || owner_ == address(0) || operator_ == address(0) || guardian_ == address(0))
        {
            revert ZeroAddress();
        }
        // A token address with no code would make every transfer "succeed"
        // without moving anything.
        if (address(token_).code.length == 0) revert NotAContract();
        token = token_;
        owner = owner_;
        operator = operator_;
        guardian = guardian_;
        dailyLimit = dailyLimit_;
        currentDay = block.timestamp / 1 days;
        emit OwnershipTransferred(address(0), owner_);
        emit OperatorSet(operator_);
        emit GuardianSet(guardian_);
        emit DailyLimitSet(dailyLimit_);
    }

    /// @notice Pay `amount` of the token to `to`, at most once per `messageId`.
    function payout(bytes32 messageId, address to, uint256 amount) external onlyOperator whenNotPaused {
        if (executed[messageId]) revert AlreadyExecuted(messageId);
        if (to == address(0)) revert ZeroAddress();
        // Paying the vault itself would count as paid without anything leaving;
        // paying the token contract would lose the funds.
        if (to == address(this) || to == address(token)) revert InvalidRecipient();
        if (amount == 0) revert ZeroAmount();

        _rollDay();
        uint256 remaining = _remaining();
        if (amount > remaining) revert DailyLimitExceeded(amount, remaining);

        // Effects before the external call (checks-effects-interactions).
        executed[messageId] = true;
        spentToday += amount;
        totalPaid += amount;
        emit Payout(messageId, to, amount);

        _safeTransfer(to, amount);
    }

    /// @notice How much can still be paid out today.
    function remainingToday() external view returns (uint256) {
        // Day-granularity window: validator timestamp drift (seconds) is irrelevant.
        // forge-lint: disable-next-line(block-timestamp)
        if (block.timestamp / 1 days != currentDay) return dailyLimit;
        return _remaining();
    }

    function pause() external {
        if (msg.sender != guardian && msg.sender != owner) revert NotGuardianOrOwner();
        paused = true;
        emit Paused(msg.sender);
    }

    function unpause() external onlyOwner {
        paused = false;
        emit Unpaused(msg.sender);
    }

    function setOperator(address operator_) external onlyOwner {
        if (operator_ == address(0)) revert ZeroAddress();
        operator = operator_;
        emit OperatorSet(operator_);
    }

    function setGuardian(address guardian_) external onlyOwner {
        if (guardian_ == address(0)) revert ZeroAddress();
        guardian = guardian_;
        emit GuardianSet(guardian_);
    }

    function setDailyLimit(uint256 limit) external onlyOwner {
        dailyLimit = limit;
        emit DailyLimitSet(limit);
    }

    /// Step 1 of 2: propose a new owner. Nothing changes until they accept.
    function transferOwnership(address newOwner) external onlyOwner {
        if (newOwner == address(0)) revert ZeroAddress();
        pendingOwner = newOwner;
        emit OwnershipTransferStarted(owner, newOwner);
    }

    /// Step 2 of 2: the proposed owner accepts.
    function acceptOwnership() external {
        if (msg.sender != pendingOwner) revert NotPendingOwner();
        emit OwnershipTransferred(owner, msg.sender);
        owner = msg.sender;
        pendingOwner = address(0);
    }

    function _rollDay() private {
        uint256 day = block.timestamp / 1 days;
        // forge-lint: disable-next-line(block-timestamp)
        if (day != currentDay) {
            currentDay = day;
            spentToday = 0;
        }
    }

    /// Safe if the owner lowers the limit below what was already spent today.
    function _remaining() private view returns (uint256) {
        return dailyLimit > spentToday ? dailyLimit - spentToday : 0;
    }

    /// Handles tokens that return `false` or nothing instead of reverting.
    function _safeTransfer(address to, uint256 amount) private {
        (bool ok, bytes memory data) = address(token).call(abi.encodeCall(IERC20.transfer, (to, amount)));
        if (!ok || (data.length != 0 && !abi.decode(data, (bool)))) revert TransferFailed();
    }
}
