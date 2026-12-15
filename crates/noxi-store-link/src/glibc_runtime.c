// Fills the store-link load-bias slots through glibc's dynamic loader.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define HIDDEN __attribute__((visibility("hidden")))

extern HIDDEN uintptr_t __noxi_store_link_bases[];
extern HIDDEN const uint64_t __noxi_store_link_count;
extern HIDDEN const int32_t __noxi_store_link_paths[];

static _Noreturn void fail(const char *path, const char *message) {
	fprintf(stderr, "noxi-store-link: %s: %s\n", path, message ? message : "unknown error");
	_exit(127);
}

// Priority 101 runs before constructors without a priority.
__attribute__((constructor(101))) static void noxi_store_link_load(void) {
	for (uint64_t slot = 0; slot < __noxi_store_link_count; slot++) {
		const char *path = (const char *)__noxi_store_link_paths + __noxi_store_link_paths[slot];
		void *handle = dlopen(path, RTLD_NOW | RTLD_LOCAL);
		struct link_map *mapping;
		if (handle == NULL || dlinfo(handle, RTLD_DI_LINKMAP, &mapping) != 0) {
			fail(path, dlerror());
		}
		// The offsets were computed from this exact file. The loader can
		// return an already loaded object that only shares a name.
		char *expected = realpath(path, NULL);
		char *actual = realpath(mapping->l_name, NULL);
		if (expected == NULL || actual == NULL || strcmp(expected, actual) != 0) {
			fail(path, "the loader mapped a different file");
		}
		free(expected);
		free(actual);
		__noxi_store_link_bases[slot] = mapping->l_addr;
	}
}
