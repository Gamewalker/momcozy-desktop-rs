/* Synthetic stand-in for libthing_security_algorithm.so (test fixture only).
 * Build: clang -target aarch64-linux-gnu -shared -nostdlib -ffreestanding -fPIC -O1
 *        -fno-stack-protector -fuse-ld=lld -o decoder.so.bin decoder.c */
typedef __builtin_va_list va_list;
typedef unsigned long size_t;
extern void *malloc(size_t);
extern void *calloc(size_t, size_t);
extern void *realloc(void *, size_t);
extern void free(void *);
extern void *memcpy(void *, const void *, size_t);
extern void *memset(void *, int, size_t);
extern size_t strlen(const char *);
extern char *strcat(char *, const char *);
extern char *strchr(const char *, int);
extern int abs(int);
extern int __vsprintf_chk(char *, int, size_t, const char *, va_list);
extern int puts(const char *);

static int fmt(char *dst, const char *format, ...) {
    va_list ap;
    __builtin_va_start(ap, format);
    int n = __vsprintf_chk(dst, 0, (size_t)-1, format, ap);
    __builtin_va_end(ap);
    return n;
}

int read_keys_from_content(const char *appkey, char ***out, int *count, const unsigned char *bmp) {
    size_t n = strlen(appkey);
    if (n == 0 || bmp[0] != 'B' || bmp[1] != 'M') return 3;
    /* Failure modes selected by the app key, for the emulator tests. */
    if (appkey[0] == '!') {
        if (appkey[1] == 'i') return puts(appkey);  /* unimplemented import */
        if (appkey[1] == 'l') for (;;) __asm__ volatile("");  /* step limit */
        if (appkey[1] == 'c') { *count = 20; return 0; }  /* too many keys */
        if (appkey[1] == 'h') return (int)(size_t)malloc((size_t)1 << 40);  /* heap limit */
        return 1;  /* non-zero status */
    }
    char *plain = calloc(n + 1, 1);
    for (size_t i = 0; i < n; i++)
        plain[i] = (char)('a' + (appkey[i] + bmp[54 + (i % 16)]) % 26);
    char *hex = malloc(2 * n + 1);
    for (size_t i = 0; i < n; i++) fmt(hex + 2 * i, "%02x", (unsigned char)plain[i]);
    free(plain);
    char *second = malloc(256);
    memset(second, 0, 256);
    /* Nine variadic arguments: the last ones come from the va_list stack area. */
    fmt(second, "%s-%d-%lx-%5.3u|%-4s|%c|%08X|%+d|%o",
        "tag", -42, 0xdeadbeefUL, 7u, "ab", 'Z', 0xbeefu, abs(-5), 8);
    char *third = realloc(second, 300);
    strcat(third, strchr("x:suffix", ':'));
    char **keys = malloc(3 * sizeof(char *));
    keys[0] = hex;
    keys[1] = third;
    keys[2] = malloc(8);
    memcpy(keys[2], "abc", 4);
    *out = keys;
    *count = 3;
    return 0;
}
