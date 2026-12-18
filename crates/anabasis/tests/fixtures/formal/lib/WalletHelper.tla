---- MODULE WalletHelper ----
EXTENDS Integers

RequiredAmount(amt, fee) == amt + fee

TerminalStatuses == {"APPROVED", "FAILED", "REFUNDED", "CANCELLED"}
====
