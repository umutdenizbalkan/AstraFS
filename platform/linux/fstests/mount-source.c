// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

/*
 * Test-only LD_PRELOAD shim for the fstests harness. Not part of AstraFS.
 *
 * fstests finds its mounts by source: findmnt must list TEST_DEV or
 * SCRATCH_DEV, and _test_unmount and _scratch_unmount unmount by that
 * source. The AstraFS mount always passes the source "astrafs" to mount(2).
 * When ASTRAFS_FSTESTS_SOURCE is set, this shim replaces that source with
 * the image path for FUSE mounts only. Every other call passes through
 * unchanged. The mount helper sets the variable for the daemon it starts.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>

typedef int (*mount_fn)(const char *, const char *, const char *,
			unsigned long, const void *);

int mount(const char *source, const char *target, const char *fstype,
	  unsigned long flags, const void *data)
{
	mount_fn real = (mount_fn)dlsym(RTLD_NEXT, "mount");
	const char *image = getenv("ASTRAFS_FSTESTS_SOURCE");

	if (!real) {
		errno = ENOSYS;
		return -1;
	}
	if (image && *image && source && fstype &&
	    strcmp(source, "astrafs") == 0 &&
	    (strcmp(fstype, "fuse") == 0 || strncmp(fstype, "fuse.", 5) == 0))
		source = image;
	return real(source, target, fstype, flags, data);
}
