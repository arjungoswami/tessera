// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

/// @notice A token whose `transfer` returns false instead of reverting, like some
/// non-standard ERC-20s. The vault must treat that as a failed payout.
contract FalseToken {
    function balanceOf(address) external pure returns (uint256) {
        return type(uint256).max;
    }

    function transfer(address, uint256) external pure returns (bool) {
        return false;
    }

    function decimals() external pure returns (uint8) {
        return 6;
    }
}
