"""Record CPython %-formatting and the decoder's regex scans: python3 pyfmt_cases.py > pyfmt-cases.json"""
import json, re, sys
fmts = ["%d", "%5d", "%-5d|", "%05d", "%+d", "% d", "%+ d", "%.3d", "%05.3d", "%-05d|", "%x", "%#x", "%#05x", "%#X", "%o", "%#o", "%#08o",
        "%u", "%i", "%c", "%5c|", "%-3c|", "%s", "%5s|", "%-5s|", "%.2s", "%05s", "%*d", "%-*d|", "%.*d", "%*.*s|", "%%", "%5%", "%%d",
        "%hd", "%ld", "%lld", "%Lx", "%hhd", "%zd", "%lu", "%llx", "%p", "%f", "%e", "%r", "%(k)s", "%", "abc%", "%5", "%q", "%d %d", "%s",
        "%.0d", "%.0x", "%#.3x", "%08.3x", "%+05d", "% 05d", "%-+5d|", "%1$d", "%#d", "%#s", "%0-5d|", "a\n%lx", "%l\nd", "%.d", "%5.d|", "%e", "%E", "%g", "%G", "%.3g", "%#g", "%#.3g", "%10.4f|", "%-+8.2e|", "%a", "%#.0f", "%#.0e", "%.0e", "%010.2f", "%.10g", "%#x %r"]
vals = [[42], [-42], [0], ["ab"], [65], [-1], [0x110000], ["xyz", 7], [7, 3], [3, 3, "abcdef"], [-3, 5], [5, -2], [], [1, 2], [0xdeadbeef], ["a"], ["it's"], ['a"b'], ["q'\"\\"], ["\xe9\xad\x01\xa0\n"], [123456789], [0x7fffffffffffffff], [1], [100000], [1234567]]
cases = []
for f in fmts:
    for v in vals:
        try:
            out = f % tuple(v)
            cases.append([f, v, out])
        except Exception as e:
            cases.append([f, v, None])
scan = []
extra = ["%s%%d%lx", "%-+ #0*.*lld %zu %c%p", "%5.2f %d", "%%%d", "x%l%d", "%ll%d%lu", "%s\n%ld", "%l\nd%ld", "%%ld", "%.*lx"]
for f in fmts + extra:
    conv = "".join(m.group(1) for m in re.finditer(r'%(?!%)[-+ #0-9.*]*(?:ll|l|z)?([sdouxXcp])', f))
    cooked = re.sub(r'%(.*?)(?:ll|l|z)([diouxX])', r'%\1\2', f)
    scan.append([f, conv, cooked])
json.dump({"format": cases, "scan": scan}, sys.stdout, separators=(",", ":"))
