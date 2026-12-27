// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

/*
 * Test-only LD_PRELOAD shim for the fstests harness. Not part of AstraFS.
 *
 * fstests finds its mounts by source: findmnt must list TEST_DEV or
 * SCRATCH_DEV, and _test_unmount and _scratch_unmount unmount by that
 * source. The AstraFS mount passes the source "astrafs" to mount(2), or
 * "astrafs-RANDOM-GROUP" for format 2. When ASTRAFS_FSTESTS_SOURCE is set,
 * this shim replaces that source with the image path for FUSE mounts only.
 *
 * A format 2 mount finds itself by its source. So when the daemon opens
 * /proc/self/mountinfo, it gets a copy with its own source in place of the
 * image path. Every other call passes through unchanged. The mount helper
 * sets the variable for the daemon it starts, and one daemon has one mount.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <unistd.h>

/* What the daemon has asked for, if the shim has replaced it. */
static char own[64];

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
	    (strcmp(source, "astrafs") == 0 || strncmp(source, "astrafs-", 8) == 0) &&
	    (strcmp(fstype, "fuse") == 0 || strncmp(fstype, "fuse.", 5) == 0)) {
		snprintf(own, sizeof(own), "%s", source);
		source = image;
	}
	return real(source, target, fstype, flags, data);
}

/* The table with the daemon's own source. -1 leaves the caller the real one. */
static int table(void)
{
	const char *image = getenv("ASTRAFS_FSTESTS_SOURCE");
	FILE *in = fopen("/proc/thread-self/mountinfo", "re");
	int copy = memfd_create("mountinfo", MFD_CLOEXEC);
	char *line = NULL, *at;
	size_t size = 0;
	int good = in && copy >= 0;

	while (good && getline(&line, &size, in) > 0) {
		at = strstr(line, " - fuse ");
		if (at && strncmp(at + 8, image, strlen(image)) == 0 &&
		    at[8 + strlen(image)] == ' ')
			good = dprintf(copy, "%.*s%s%s", (int)(at + 8 - line), line,
				       own, at + 8 + strlen(image)) > 0;
		else
			good = dprintf(copy, "%s", line) > 0;
	}
	good = good && !ferror(in) && lseek(copy, 0, SEEK_SET) == 0;
	free(line);
	if (in)
		fclose(in);
	if (!good && copy >= 0)
		close(copy);
	return good ? copy : -1;
}

int open64(const char *path, int flags, ...)
{
	int (*real)(const char *, int, ...) =
		(int (*)(const char *, int, ...))dlsym(RTLD_NEXT, "open64");
	mode_t mode;
	va_list more;
	int copy;

	if (own[0] && strcmp(path, "/proc/self/mountinfo") == 0) {
		copy = table();
		if (copy >= 0)
			return copy;
	}
	va_start(more, flags);
	mode = va_arg(more, mode_t);
	va_end(more);
	return real(path, flags, mode);
}
