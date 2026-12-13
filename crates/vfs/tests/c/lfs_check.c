// Cross-check tool: the reference C littlefs on a flash image file.
// Not built by cargo. To use it (see `c_littlefs_cross_check` in
// tests/flash_basic.rs):
//
//   L=<littlefs C sources, v2.9 or later>   # e.g. the littlefs/ directory
//                                           # inside the littlefs2-sys crate
//   gcc -O1 -std=c99 -I$L -DLFS_NO_DEBUG -DLFS_NO_WARN -DLFS_NO_ERROR
//       -o lfs_check tests/c/lfs_check.c $L/lfs.c $L/lfs_util.c      (one line)
//   STATIONFS_LFS_C_CHECK=$PWD/lfs_check cargo test --test flash_basic c_littlefs
//
//   lfs_check <image> <block_size> <cache> <read> <prog> <lookahead> <cycles> <cmd>
//     ls              mount, print every entry: "<path> d" or
//                     "<path> f <size> <fnv64 of content> <mtime attribute>"
//     mutate          mount, change the tree, unmount, write the image back
//     rename-cut <from> <to> <n> <0|1>
//                     rename with a power cut at the n-th program/erase
//                     (1: that operation still completes), then list what
//                     the next mount sees
//     neighbour       (no image) shows that C littlefs hides the directory
//                     entry after the source of a half-done rename until the
//                     first write
//     failed-rename   (no image) shows that C littlefs deletes the source of
//                     a rename whose first commit failed, at the next commit
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include "lfs.h"

static uint8_t *img;
static uint32_t bs, bc;
static long fail_prog_after = -1; // fail the N-th program/erase from now (0 = next)
static int fail_complete = 0;     // the failing operation is applied first
static long violations = 0;

static int bd_read(const struct lfs_config *c, lfs_block_t b, lfs_off_t o, void *buf, lfs_size_t n) {
    if (b >= bc || o + n > bs) return LFS_ERR_IO;
    memcpy(buf, img + (size_t)b * bs + o, n);
    return 0;
}
static int bd_prog(const struct lfs_config *c, lfs_block_t b, lfs_off_t o, const void *buf, lfs_size_t n) {
    if (b >= bc || o + n > bs) return LFS_ERR_IO;
    if (fail_prog_after == -2) return LFS_ERR_IO;
    int cut = 0;
    if (fail_prog_after == 0) { fail_prog_after = -2; if (!fail_complete) return LFS_ERR_IO; cut = 1; }
    if (fail_prog_after > 0) fail_prog_after--;
    const uint8_t *d = buf;
    uint8_t *p = img + (size_t)b * bs + o;
    for (lfs_size_t i = 0; i < n; i++) {
        if ((p[i] & d[i]) != d[i]) violations++;
        p[i] &= d[i];
    }
    return cut ? LFS_ERR_IO : 0;
}
static int bd_erase(const struct lfs_config *c, lfs_block_t b) {
    if (b >= bc) return LFS_ERR_IO;
    if (fail_prog_after == -2) return LFS_ERR_IO;
    int cut = 0;
    if (fail_prog_after == 0) { fail_prog_after = -2; if (!fail_complete) return LFS_ERR_IO; cut = 1; }
    if (fail_prog_after > 0) fail_prog_after--;
    memset(img + (size_t)b * bs, 0xff, bs);
    return cut ? LFS_ERR_IO : 0;
}
static int bd_sync(const struct lfs_config *c) { return 0; }

static uint64_t fnv(const uint8_t *d, size_t n, uint64_t h) {
    for (size_t i = 0; i < n; i++) { h ^= d[i]; h *= 0x100000001b3ULL; }
    return h;
}

static int walk(lfs_t *lfs, const char *dir) {
    lfs_dir_t d;
    int err = lfs_dir_open(lfs, &d, dir);
    if (err) { printf("ERROR opendir %s: %d\n", dir, err); return err; }
    struct lfs_info info;
    char path[4096];
    while ((err = lfs_dir_read(lfs, &d, &info)) > 0) {
        if (!strcmp(info.name, ".") || !strcmp(info.name, "..")) continue;
        snprintf(path, sizeof path, "%s%s%s", dir, strcmp(dir, "/") ? "/" : "", info.name);
        if (info.type == LFS_TYPE_DIR) {
            printf("%s d\n", path);
            int e = walk(lfs, path);
            if (e) return e;
        } else {
            lfs_file_t f;
            int e = lfs_file_open(lfs, &f, path, LFS_O_RDONLY);
            if (e) { printf("ERROR open %s: %d\n", path, e); return e; }
            uint64_t h = 0xcbf29ce484222325ULL;
            uint8_t buf[777];
            lfs_ssize_t n;
            size_t total = 0;
            while ((n = lfs_file_read(lfs, &f, buf, sizeof buf)) > 0) { h = fnv(buf, n, h); total += n; }
            if (n < 0) { printf("ERROR read %s: %d\n", path, (int)n); return n; }
            lfs_file_close(lfs, &f);
            uint32_t mtime = 0;
            lfs_getattr(lfs, path, 0x74, &mtime, 4);
            if (total != info.size) { printf("ERROR size %s\n", path); return -1; }
            printf("%s f %zu %016llx %u\n", path, total, (unsigned long long)h, mtime);
        }
    }
    if (err < 0) { printf("ERROR readdir %s: %d\n", dir, err); return err; }
    lfs_dir_close(lfs, &d);
    return 0;
}

static void put(lfs_t *lfs, const char *path, size_t n, uint8_t seed) {
    lfs_file_t f;
    if (lfs_file_open(lfs, &f, path, LFS_O_WRONLY | LFS_O_CREAT | LFS_O_TRUNC)) { printf("ERROR create %s\n", path); exit(2); }
    uint8_t *b = malloc(n + 1);
    for (size_t i = 0; i < n; i++) b[i] = (uint8_t)(seed + i * 7 + (i >> 8));
    if (lfs_file_write(lfs, &f, b, n) != (lfs_ssize_t)n) { printf("ERROR write %s\n", path); exit(2); }
    if (lfs_file_close(lfs, &f)) { printf("ERROR close %s\n", path); exit(2); }
    free(b);
}

static void list_root(lfs_t *lfs, const char *label) {
    lfs_dir_t d; struct lfs_info info;
    printf("%s:", label);
    lfs_dir_open(lfs, &d, "/");
    while (lfs_dir_read(lfs, &d, &info) > 0) printf(" %s", info.name);
    lfs_dir_close(lfs, &d);
    printf("\n");
}

int main(int argc, char **argv) {
    if (argc < 9) { fprintf(stderr, "usage\n"); return 2; }
    bs = atoi(argv[2]);
    struct lfs_config cfg = {0};
    cfg.read = bd_read; cfg.prog = bd_prog; cfg.erase = bd_erase; cfg.sync = bd_sync;
    cfg.block_size = bs;
    cfg.cache_size = atoi(argv[3]);
    cfg.read_size = atoi(argv[4]);
    cfg.prog_size = atoi(argv[5]);
    cfg.lookahead_size = atoi(argv[6]);
    cfg.block_cycles = atoi(argv[7]);
    const char *cmd = argv[8];
    lfs_t lfs;

    if (!strcmp(cmd, "neighbour")) {
        bc = 32; cfg.block_count = bc;
        img = malloc((size_t)bs * bc); memset(img, 0xff, (size_t)bs * bc);
        lfs_format(&lfs, &cfg); lfs_mount(&lfs, &cfg);
        lfs_mkdir(&lfs, "a"); lfs_mkdir(&lfs, "emptydir"); put(&lfs, "g", 5000, 1);
        lfs_mkdir(&lfs, "keep"); put(&lfs, "keep/file", 700, 2); lfs_mkdir(&lfs, "victim");
        lfs_unmount(&lfs);
        lfs_mount(&lfs, &cfg);
        list_root(&lfs, "before rename        ");
        fail_prog_after = 1; // first commit (create in /a) lands, the second (delete in /) does not
        int r = lfs_rename(&lfs, "g", "a/g");
        printf("rename with power cut between its two commits -> %d\n", r);
        fail_prog_after = -1;
        lfs_t lfs2;
        int m = lfs_mount(&lfs2, &cfg);
        printf("mount after cut -> %d\n", m);
        list_root(&lfs2, "after cut, read-only ");
        struct lfs_info info;
        printf("stat keep -> %d\n", lfs_stat(&lfs2, "keep", &info));
        printf("stat keep/file -> %d\n", lfs_stat(&lfs2, "keep/file", &info));
        printf("mkdir zz (first write) -> %d\n", lfs_mkdir(&lfs2, "zz"));
        list_root(&lfs2, "after the first write");
        printf("stat keep -> %d\n", lfs_stat(&lfs2, "keep", &info));
        return 0;
    }

    if (!strcmp(cmd, "failed-rename")) {
        // A rename across directories whose FIRST commit fails (here: I/O
        // error on the program), then life goes on without a remount.
        bc = 32; cfg.block_count = bc;
        img = malloc((size_t)bs * bc); memset(img, 0xff, (size_t)bs * bc);
        lfs_format(&lfs, &cfg); lfs_mount(&lfs, &cfg);
        lfs_mkdir(&lfs, "d"); put(&lfs, "top", 300, 1);
        list_root(&lfs, "before             ");
        fail_prog_after = 0;
        int r = lfs_rename(&lfs, "top", "d/moved");
        printf("rename whose first commit fails -> %d\n", r);
        fail_prog_after = -1;
        struct lfs_info info;
        printf("stat top -> %d, stat d/moved -> %d\n", lfs_stat(&lfs, "top", &info), lfs_stat(&lfs, "d/moved", &info));
        printf("mkdir zz (any later commit) -> %d\n", lfs_mkdir(&lfs, "zz"));
        printf("stat top -> %d, stat d/moved -> %d\n", lfs_stat(&lfs, "top", &info), lfs_stat(&lfs, "d/moved", &info));
        printf("mkdir yy -> %d\n", lfs_mkdir(&lfs, "yy"));
        list_root(&lfs, "after two more ops ");
        lfs_unmount(&lfs);
        lfs_t lfs2; lfs_mount(&lfs2, &cfg);
        list_root(&lfs2, "after a remount    ");
        printf("stat top -> %d, stat d/moved -> %d\n", lfs_stat(&lfs2, "top", &info), lfs_stat(&lfs2, "d/moved", &info));
        printf("mkdir xx -> %d\n", lfs_mkdir(&lfs2, "xx"));
        list_root(&lfs2, "after first write  ");
        return 0;
    }

    FILE *fp = fopen(argv[1], "rb");
    if (!fp) { perror("image"); return 2; }
    fseek(fp, 0, SEEK_END); long size = ftell(fp); fseek(fp, 0, SEEK_SET);
    img = malloc(size);
    if (fread(img, 1, size, fp) != (size_t)size) return 2;
    fclose(fp);
    bc = size / bs; cfg.block_count = bc;
    int err = lfs_mount(&lfs, &cfg);
    if (err) { printf("ERROR mount: %d\n", err); return 1; }
    if (!strcmp(cmd, "ls")) {
        int e = walk(&lfs, "/");
        lfs_unmount(&lfs);
        return e ? 1 : 0;
    }
    if (!strcmp(cmd, "rename-cut") && argc >= 13) {
        // ... rename-cut <from> <to> <n> <complete 0|1>: rename with the
        // power cut at the n-th program/erase, then list what a reboot sees.
        fail_prog_after = atol(argv[11]);
        fail_complete = atoi(argv[12]);
        int r = lfs_rename(&lfs, argv[9], argv[10]);
        printf("rename -> %d (%s)\n", r, fail_prog_after == -2 ? "cut happened" : "no cut");
        fail_prog_after = -1;
        lfs_t lfs2;
        if (lfs_mount(&lfs2, &cfg)) { printf("ERROR remount\n"); return 1; }
        return walk(&lfs2, "/") ? 1 : 0;
    }
    if (!strcmp(cmd, "mutate")) {
        // Things a foreign littlefs implementation would do to our image.
        lfs_mkdir(&lfs, "c-dir");
        put(&lfs, "c-dir/inline", 100, 3);
        put(&lfs, "c-dir/large", 20000, 4);
        put(&lfs, "c-top", 300, 5);
        for (int i = 0; i < 40; i++) { char p[64]; snprintf(p, sizeof p, "c-dir/n%02d", i); put(&lfs, p, i * 9, i); }
        for (int i = 0; i < 40; i += 3) { char p[64]; snprintf(p, sizeof p, "c-dir/n%02d", i); lfs_remove(&lfs, p); }
        lfs_rename(&lfs, "c-top", "c-dir/moved");
        lfs_file_t f;
        if (!lfs_file_open(&lfs, &f, "c-append", LFS_O_WRONLY | LFS_O_CREAT | LFS_O_APPEND)) {
            for (int i = 0; i < 30; i++) { lfs_file_write(&lfs, &f, "appended by C\n", 14); lfs_file_sync(&lfs, &f); }
            lfs_file_close(&lfs, &f);
        }
        uint32_t t = 1234567890;
        lfs_setattr(&lfs, "c-dir/large", 0x74, &t, 4);
        lfs_unmount(&lfs);
        if (violations) { printf("ERROR %ld NOR violations\n", violations); return 1; }
        fp = fopen(argv[1], "wb");
        fwrite(img, 1, size, fp); fclose(fp);
        printf("ok\n");
        return 0;
    }
    return 2;
}
