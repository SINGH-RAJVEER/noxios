# The column counts bytes: the two-byte "é" before the attribute counts twice.
(builtins.unsafeGetAttrPos "a" { /* é */ a = 1; }).column
