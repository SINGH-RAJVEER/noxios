# Interpolating a path into a path appends its text; nothing is copied to the store.
[
	(/${./.}/dir == ./dir)
	(./a/${./.}/b == ./a + toString ./. + "/b")
]
