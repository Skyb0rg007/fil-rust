/* The libc's services beyond the core, written out as a transcript: message
 * catalogs, names and addresses, users and groups, terminals, patterns,
 * character sets, option parsing, stream scanning, temporary files, path
 * names, random numbers, obstacks, directory scans and child processes. The
 * same source is built for the host, and the two transcripts must match. */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <error.h>
#include <fcntl.h>
#include <fnmatch.h>
#include <getopt.h>
#include <glob.h>
#include <gnu/libc-version.h>
#include <grp.h>
#include <iconv.h>
#include <ifaddrs.h>
#include <libintl.h>
#include <net/if.h>
#include <netdb.h>
#include <netinet/in.h>
#include <obstack.h>
#include <pwd.h>
#include <regex.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdio_ext.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/random.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

/* <libgen.h> would make basename POSIX's; both are wanted here. */
extern char *dirname(char *);
extern char *__xpg_basename(char *);
extern int _obstack_allocated_p(struct obstack *, void *);
extern char **environ;

static char out[1 << 17];
static size_t used;

size_t transcript_length(void) { return used; }
int transcript_byte(size_t index) { return (unsigned char)out[index]; }

static void text(const char *s) { while (s && *s && used < sizeof out) out[used++] = *s++; }
static void num(long long value)
{
    char digits[24];
    snprintf(digits, sizeof digits, "%lld", value);
    text(digits);
}
static void line(const char *name) { text("\n"); text(name); }
static void field(long long value) { text(" "); num(value); }
static void sign(int value) { field(value < 0 ? -1 : value > 0); }
static void str(const char *s) { text(" \""); text(s ? s : "(null)"); text("\""); }
static void error_number(void) { text(" errno="); num(errno); errno = 0; }

static char directory[4096];

/* `name` in the directory the test gave. */
static const char *in_dir(const char *name)
{
    static char path[2][4096];
    static int which;
    which = !which;
    snprintf(path[which], sizeof path[which], "%s/%s", directory, name);
    return path[which];
}

/* `path` without the directory in front. */
static const char *relative(const char *path)
{
    size_t length = strlen(directory);
    return strncmp(path, directory, length) == 0 ? path + length : path;
}

static void make_file(const char *name, const char *contents)
{
    FILE *file = fopen(in_dir(name), "w");
    fputs(contents, file);
    fclose(file);
}

static void catalogs(void)
{
    line("gettext"); str(gettext("hello")); str(dgettext("other", "there")); str(dcgettext("other", "again", LC_MESSAGES));
    line("ngettext"); str(ngettext("one", "many", 1)); str(ngettext("one", "many", 2)); str(dngettext("d", "one", "many", 0));
    line("textdomain"); str(textdomain(NULL)); str(textdomain("fil-rust-test")); str(textdomain(NULL));
    line("bindtextdomain"); str(bindtextdomain("fil-rust-test", "/nowhere/locale")); str(bindtextdomain("fil-rust-test", NULL));
    line("codeset"); str(bind_textdomain_codeset("fil-rust-test", NULL)); str(bind_textdomain_codeset("fil-rust-test", "UTF-8"));
    str(bind_textdomain_codeset("fil-rust-test", NULL));
    textdomain("messages");
}

static void address(const struct sockaddr *address)
{
    char host[NI_MAXHOST], service[NI_MAXSERV];
    int status = getnameinfo(address, address->sa_family == AF_INET6 ? sizeof(struct sockaddr_in6) : sizeof(struct sockaddr_in),
                             host, sizeof host, service, sizeof service, NI_NUMERICHOST | NI_NUMERICSERV);
    field(status);
    if (status == 0) { str(host); str(service); }
}

static void names(void)
{
    unsigned char bytes[16];
    char back[INET6_ADDRSTRLEN];
    static const char *v4[] = { "127.0.0.1", "10.1.2.3", "256.1.1.1", "1.2.3", "" };
    for (int i = 0; i < 5; i++) {
        line("inet_pton4"); str(v4[i]); field(inet_pton(AF_INET, v4[i], bytes));
        str(inet_ntop(AF_INET, bytes, back, sizeof back));
        struct in_addr parsed;
        field(inet_aton(v4[i], &parsed)); field(inet_addr(v4[i])); field(inet_network(v4[i]));
    }
    static const char *v6[] = { "::1", "fe80::1:2", "::ffff:1.2.3.4", "1::2::3" };
    for (int i = 0; i < 4; i++) {
        line("inet_pton6"); str(v6[i]); field(inet_pton(AF_INET6, v6[i], bytes));
        str(inet_ntop(AF_INET6, bytes, back, sizeof back));
    }
    line("inet_ntop small"); str(inet_ntop(AF_INET, bytes, back, 4)); error_number();
    line("inet_pton family"); field(inet_pton(12345, "1.2.3.4", bytes)); error_number();
    struct in_addr a = { htonl(0x0a000001) };
    line("inet_ntoa"); str(inet_ntoa(a));
    struct in_addr made = inet_makeaddr(10, 5);
    line("inet_makeaddr"); field(ntohl(made.s_addr)); field(inet_lnaof(made)); field(inet_netof(made));

    struct addrinfo hints = { 0 }, *found = NULL;
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    hints.ai_flags = AI_NUMERICHOST | AI_NUMERICSERV | AI_CANONNAME;
    static const char *hosts[] = { "127.0.0.1", "::1", "not a host" };
    for (int i = 0; i < 3; i++) {
        int status = getaddrinfo(hosts[i], "8080", &hints, &found);
        line("getaddrinfo"); str(hosts[i]); field(status);
        if (status) { str(gai_strerror(status)); continue; }
        for (struct addrinfo *at = found; at; at = at->ai_next) {
            line(" entry"); field(at->ai_family); field(at->ai_socktype); field(at->ai_protocol); field(at->ai_addrlen);
            str(at->ai_canonname); address(at->ai_addr);
        }
        freeaddrinfo(found);
    }
    line("gai_strerror"); str(gai_strerror(EAI_AGAIN)); str(gai_strerror(EAI_NONAME));

    struct hostent *host = gethostbyname("127.0.0.1");
    line("gethostbyname"); field(host != NULL);
    if (host) { str(host->h_name); field(host->h_addrtype); field(host->h_length); field(host->h_addr_list[1] == NULL); }

    line("if_nametoindex"); field(if_nametoindex("lo") > 0); field(if_nametoindex("no-such-interface")); error_number();
    char name[IF_NAMESIZE];
    line("if_indextoname"); str(if_indextoname(if_nametoindex("lo"), name));
    struct if_nameindex *interfaces = if_nameindex();
    int count = 0, has_lo = 0;
    for (struct if_nameindex *at = interfaces; at && at->if_index; at++) { count++; has_lo |= strcmp(at->if_name, "lo") == 0; }
    if_freenameindex(interfaces);
    line("if_nameindex"); field(count > 0); field(has_lo);

    struct ifaddrs *addresses;
    line("getifaddrs"); field(getifaddrs(&addresses));
    for (struct ifaddrs *at = addresses; at; at = at->ifa_next)
        if (strcmp(at->ifa_name, "lo") == 0 && at->ifa_addr && at->ifa_addr->sa_family == AF_INET) {
            line(" lo"); field(at->ifa_flags & 1); address(at->ifa_addr); address(at->ifa_netmask);
        }
    freeifaddrs(addresses);

    struct servent *service = getservbyname("no-such-service", "tcp");
    line("getservbyname"); field(service != NULL);
    struct protoent *protocol = getprotobynumber(6);
    line("getprotobynumber"); field(protocol != NULL);
    if (protocol) str(protocol->p_name);
    line("in6addr"); field(memcmp(&in6addr_loopback, &(struct in6_addr)IN6ADDR_LOOPBACK_INIT, 16)); field(in6addr_any.s6_addr[15]);
}

static void users(void)
{
    struct passwd *me = getpwuid(getuid());
    line("getpwuid"); field(me != NULL);
    if (!me) return;
    char name[256];
    snprintf(name, sizeof name, "%s", me->pw_name);
    str(me->pw_name); field(me->pw_uid); field(me->pw_gid); str(me->pw_dir); str(me->pw_shell);
    struct passwd *again = getpwnam(name);
    line("getpwnam"); field(again && again->pw_uid == getuid());
    line("getpwnam missing"); field(getpwnam("no-such-user-fil-rust") == NULL);

    struct passwd entry, *result;
    char small[4], buffer[4096];
    line("getpwuid_r small"); field(getpwuid_r(getuid(), &entry, small, sizeof small, &result)); field(result == NULL);
    line("getpwuid_r"); field(getpwuid_r(getuid(), &entry, buffer, sizeof buffer, &result)); field(result == &entry);
    str(entry.pw_name); field(entry.pw_name >= buffer && entry.pw_name < buffer + sizeof buffer);
    line("getpwnam_r missing"); field(getpwnam_r("no-such-user-fil-rust", &entry, buffer, sizeof buffer, &result)); field(result == NULL);

    struct group *group = getgrgid(getgid());
    line("getgrgid"); field(group != NULL);
    if (group) {
        str(group->gr_name); field(group->gr_gid);
        int members = 0;
        while (group->gr_mem[members]) members++;
        field(members >= 0);
    }
    gid_t groups[64];
    int ngroups = 64;
    line("getgrouplist"); field(getgrouplist(name, getgid(), groups, &ngroups) >= 1); field(ngroups >= 1); field(groups[0] == getgid());

    setpwent();
    int listed = 0;
    while (getpwent()) listed++;
    endpwent();
    line("getpwent"); field(listed > 0);
    setgrent();
    struct group *first = getgrent();
    line("getgrent"); field(first != NULL);
    endgrent();
}

static void terminals(void)
{
    int master = posix_openpt(O_RDWR | O_NOCTTY);
    line("posix_openpt"); field(master >= 0);
    if (master < 0) { error_number(); return; }
    field(grantpt(master)); field(unlockpt(master));
    char name[128], *shared = ptsname(master);
    line("ptsname"); field(ptsname_r(master, name, sizeof name)); field(strcmp(name, shared));
    field(strncmp(name, "/dev/pts/", 9)); field(ptsname_r(master, name, 3));
    int slave = open(name, O_RDWR | O_NOCTTY);
    line("open slave"); field(slave >= 0);
    if (slave < 0) { close(master); return; }
    char tty[128];
    line("ttyname"); field(strcmp(ttyname(slave), name)); field(ttyname_r(slave, tty, sizeof tty)); field(strcmp(tty, name));
    field(ttyname_r(slave, tty, 2)); field(isatty(slave));
    line("ttyname of a file"); field(ttyname(0 + open("/dev/null", O_RDONLY)) == NULL); error_number();

    struct termios settings;
    line("tcgetattr"); field(tcgetattr(slave, &settings));
    field(cfsetospeed(&settings, B9600)); field(cfsetispeed(&settings, B4800));
    field(cfgetospeed(&settings) == B9600); field(cfgetispeed(&settings) == B4800);
    cfmakeraw(&settings);
    field(settings.c_lflag & ICANON); field(settings.c_cflag & CS8);
    line("tcsetattr"); field(tcsetattr(slave, TCSANOW, &settings));
    struct termios back;
    tcgetattr(slave, &back);
    field(back.c_lflag & ICANON); field(cfgetospeed(&back) == B9600);
    line("tcflush"); field(tcflush(slave, TCIOFLUSH)); field(tcdrain(slave));
    line("tcgetattr file"); field(tcgetattr(open("/dev/null", O_RDONLY), &settings)); error_number();
    char path[16];
    line("ctermid"); str(ctermid(path)); str(ctermid(NULL));
    close(slave);
    close(master);
}

static void patterns(void)
{
    static const char *pairs[][2] = {
        { "*.c", "main.c" }, { "*.c", "main.h" }, { "?a[bc]", "xab" }, { "[!a]*", "abc" }, { "a*", ".a" },
        { "*", "dir/file" }, { "\\*", "*" }, { "[[:digit:]]x", "7x" }, { "A*", "abc" },
    };
    for (int i = 0; i < 9; i++) {
        line("fnmatch"); str(pairs[i][0]); str(pairs[i][1]);
        field(fnmatch(pairs[i][0], pairs[i][1], 0)); field(fnmatch(pairs[i][0], pairs[i][1], FNM_PATHNAME | FNM_PERIOD));
        field(fnmatch(pairs[i][0], pairs[i][1], FNM_CASEFOLD));
    }

    mkdir(in_dir("glob"), 0700);
    make_file("glob/b.txt", "");
    make_file("glob/a.txt", "");
    make_file("glob/c.dat", "");
    mkdir(in_dir("glob/sub"), 0700);
    glob_t found;
    char pattern[4096];
    snprintf(pattern, sizeof pattern, "%s/glob/*.txt", directory);
    line("glob"); field(glob(pattern, 0, NULL, &found)); field(found.gl_pathc);
    for (size_t i = 0; i < found.gl_pathc; i++) str(relative(found.gl_pathv[i]));
    field(found.gl_pathv[found.gl_pathc] == NULL);
    snprintf(pattern, sizeof pattern, "%s/glob/*.dat", directory);
    line("glob append"); field(glob(pattern, GLOB_APPEND, NULL, &found)); field(found.gl_pathc);
    for (size_t i = 0; i < found.gl_pathc; i++) str(relative(found.gl_pathv[i]));
    globfree(&found);
    found.gl_offs = 2;
    snprintf(pattern, sizeof pattern, "%s/glob/*", directory);
    line("glob offsets"); field(glob(pattern, GLOB_DOOFFS | GLOB_MARK, NULL, &found)); field(found.gl_pathc);
    field(found.gl_pathv[0] == NULL); field(found.gl_pathv[1] == NULL);
    for (size_t i = 0; i < found.gl_pathc; i++) str(relative(found.gl_pathv[2 + i]));
    globfree(&found);
    snprintf(pattern, sizeof pattern, "%s/glob/*.none", directory);
    line("glob none"); field(glob(pattern, 0, NULL, &found));
    line("glob nocheck"); field(glob(pattern, GLOB_NOCHECK, NULL, &found)); field(found.gl_pathc); str(relative(found.gl_pathv[0]));
    globfree(&found);
    snprintf(pattern, sizeof pattern, "%s/glob/{a,c}.*", directory);
    line("glob brace"); field(glob(pattern, GLOB_BRACE, NULL, &found)); field(found.gl_pathc);
    for (size_t i = 0; i < found.gl_pathc; i++) str(relative(found.gl_pathv[i]));
    globfree(&found);

    regex_t regex;
    regmatch_t matches[4];
    line("regcomp"); field(regcomp(&regex, "([a-z]+)-([0-9]+)", REG_EXTENDED)); field(regex.re_nsub);
    static const char *subjects[] = { "abc-123", "xx ab-9 yy", "ABC-1", "none" };
    for (int i = 0; i < 4; i++) {
        line("regexec"); str(subjects[i]); field(regexec(&regex, subjects[i], 4, matches, 0));
        for (int j = 0; j < 4; j++) { field(matches[j].rm_so); field(matches[j].rm_eo); }
    }
    line("regexec notbol"); field(regexec(&regex, "abc-1", 0, NULL, REG_NOTBOL));
    const char *bounded = "zzz-1 ab-22 q";
    matches[0].rm_so = 6;
    matches[0].rm_eo = 11;
    line("regexec startend"); field(regexec(&regex, bounded, 3, matches, REG_STARTEND));
    for (int j = 0; j < 3; j++) { field(matches[j].rm_so); field(matches[j].rm_eo); }
    regfree(&regex);
    line("regcomp icase nosub"); field(regcomp(&regex, "^hello", REG_ICASE | REG_NOSUB | REG_NEWLINE));
    field(regexec(&regex, "say\nHeLLo", 1, matches, 0));
    regfree(&regex);
    line("regcomp basic"); field(regcomp(&regex, "a\\(b*\\)c", 0)); field(regex.re_nsub);
    field(regexec(&regex, "xabbbc", 2, matches, 0)); field(matches[1].rm_so); field(matches[1].rm_eo);
    regfree(&regex);
    static const char *bad[] = { "a(", "[z-a]", "*a", "a{1", "\\" };
    for (int i = 0; i < 5; i++) {
        char message[128], tiny[6];
        int status = regcomp(&regex, bad[i], REG_EXTENDED);
        line("regcomp bad"); str(bad[i]); field(status);
        if (status) {
            field(regerror(status, &regex, message, sizeof message)); str(message);
            field(regerror(status, &regex, tiny, sizeof tiny)); str(tiny);
            field(regerror(status, &regex, NULL, 0));
        } else regfree(&regex);
    }
}

static void convert(const char *to, const char *from, const char *input, size_t length, size_t room)
{
    iconv_t descriptor = iconv_open(to, from);
    line("iconv_open"); str(to); str(from); field(descriptor == (iconv_t)-1);
    if (descriptor == (iconv_t)-1) { error_number(); return; }
    char output[64] = { 0 };
    char *in = (char *)input, *at = output;
    size_t left = length, out_left = room;
    errno = 0;
    size_t result = iconv(descriptor, &in, &left, &at, &out_left);
    line(" iconv"); field((long long)result); error_number(); field(in - input); field(left); field(at - output); field(out_left);
    text(" [");
    for (char *c = output; c < at; c++) { num((unsigned char)*c); text(","); }
    text("]");
    line(" iconv reset"); field((long long)iconv(descriptor, NULL, NULL, &at, &out_left)); field(at - output);
    field((long long)iconv(descriptor, NULL, NULL, NULL, NULL));
    field(iconv_close(descriptor));
}

static void charsets(void)
{
    convert("UTF-16LE", "UTF-8", "h\xc3\xa9llo", 6, sizeof(char[64]));
    convert("UTF-8", "ISO-8859-1", "caf\xe9", 4, 64);
    convert("ASCII", "UTF-8", "ab\xc3\xa9", 4, 64);
    convert("UTF-8", "UTF-8", "a\xff" "b", 3, 64);
    convert("UTF-8", "UTF-8", "a\xe2\x82", 3, 64);
    convert("UTF-32BE", "UTF-8", "abcdef", 6, 9);
    convert("ASCII//TRANSLIT", "UTF-8", "\xc3\xa9t\xc3\xa9", 6, 64);
    convert("no-such-charset", "UTF-8", "", 0, 0);
}

static void options(void)
{
    char *arguments[] = { "prog", "-a", "file1", "-bvalue", "--long=3", "-c", "x", "--flag", "file2", "-z", "--", "-a", NULL };
    int count = 12, flag = 0;
    struct option longs[] = {
        { "long", required_argument, NULL, 'L' },
        { "flag", no_argument, &flag, 7 },
        { "maybe", optional_argument, NULL, 'M' },
        { NULL, 0, NULL, 0 },
    };
    opterr = 0;
    optind = 0;
    int option, index;
    line("getopt_long");
    while ((option = getopt_long(count, arguments, "ab:c:", longs, &index)) != -1) {
        text(" ("); num(option); text(" "); text(optarg ? optarg : "-"); text(" "); num(optind); text(" "); num(optopt); text(")");
    }
    field(optind); field(flag);
    line(" permuted");
    for (int i = 0; i < count; i++) str(arguments[i]);

    char *more[] = { "prog", "-x", "-y", "arg", "rest", NULL };
    optind = 0;
    line("getopt posix");
    while ((option = getopt(5, more, "+xy:")) != -1) { text(" ("); num(option); text(" "); text(optarg ? optarg : "-"); text(")"); }
    field(optind);
    char *missing[] = { "prog", "-y", NULL };
    optind = 0;
    line("getopt missing"); field(getopt(2, missing, ":y:")); field(optopt); field(optind);
    optind = 0;
    field(getopt(2, missing, "y:")); field(optopt);
    char *only[] = { "prog", "-long=5", "-m", NULL };
    optind = 0;
    line("getopt_long_only");
    while ((option = getopt_long_only(3, only, "m", longs, &index)) != -1) { text(" ("); num(option); text(" "); text(optarg ? optarg : "-"); text(")"); }
    char *ambiguous[] = { "prog", "--ma=1", "--unknown", NULL };
    optind = 0;
    line("getopt_long errors");
    while ((option = getopt_long(3, ambiguous, "", longs, &index)) != -1) { text(" ("); num(option); text(" "); text(optarg ? optarg : "-"); text(")"); }
    opterr = 1;
    optind = 1;
}

static void scanning(void)
{
    make_file("scan.txt", "  42 word 3.5e2 0x1f rest-of-line\n17 99\n");
    FILE *file = fopen(in_dir("scan.txt"), "r");
    int a = 0, hex = 0, b = 0, c = 0;
    char word[16] = "", rest[32] = "";
    double d = 0;
    line("fscanf"); field(fscanf(file, "%d %15s %lf %x %31[^\n]", &a, word, &d, &hex, rest));
    field(a); str(word); field((long long)d); field(hex); str(rest);
    field(fscanf(file, "%d%d", &b, &c)); field(b); field(c);
    field(fscanf(file, "%d", &b)); field(feof(file));
    fclose(file);
    file = fopen(in_dir("scan.txt"), "r");
    line("fscanf mismatch"); field(fscanf(file, "%d", &a)); field(fscanf(file, "%d", &a)); field(fgetc(file));
    fclose(file);
    file = fopen(in_dir("ext.txt"), "w+");
    fputs("abc", file);
    line("stdio_ext"); field(__fpending(file)); field(__fwriting(file) != 0); field(__fwritable(file) != 0); field(__freadable(file) != 0);
    fflush(file);
    field(__fpending(file));
    rewind(file);
    fgetc(file);
    field(__freading(file) != 0);
    field(__fsetlocking(file, FSETLOCKING_BYCALLER));
    fclose(file);
}

static void temporary(void)
{
    char name[4096];
    snprintf(name, sizeof name, "%s/tmpXXXXXX", directory);
    int fd = mkstemp(name);
    line("mkstemp"); field(fd >= 0); field(strlen(relative(name))); field(strstr(name, "XXXXXX") == NULL);
    struct stat status;
    fstat(fd, &status);
    field(status.st_mode & 0777);
    close(fd);
    unlink(name);
    snprintf(name, sizeof name, "%s/tmpXXXXXX.txt", directory);
    fd = mkstemps(name, 4);
    line("mkstemps"); field(fd >= 0); field(strcmp(name + strlen(name) - 4, ".txt"));
    close(fd);
    unlink(name);
    snprintf(name, sizeof name, "%s/tmpXXXXXX", directory);
    fd = mkostemp(name, O_CLOEXEC);
    line("mkostemp"); field(fd >= 0); field((fcntl(fd, F_GETFD) & FD_CLOEXEC) != 0);
    close(fd);
    unlink(name);
    snprintf(name, sizeof name, "%s/dirXXXXXX", directory);
    char *made = mkdtemp(name);
    line("mkdtemp"); field(made == name); stat(name, &status); field(S_ISDIR(status.st_mode)); field(status.st_mode & 0777);
    rmdir(name);
    snprintf(name, sizeof name, "%s/badXXXX", directory);
    line("mkstemp bad"); field(mkstemp(name)); error_number(); str(relative(name));
    snprintf(name, sizeof name, "%s/tmpXXXXXX", directory);
    line("mktemp"); field(mktemp(name) == name); field(strstr(name, "XXXXXX") == NULL);
}

static void paths(void)
{
    static const char *cases[] = { "/usr/lib", "/usr/lib/", "usr", "/", "//", "///", "", ".", "..", "a//b//", "///a", "//a", "a/b/c" };
    for (int i = 0; i < 13; i++) {
        char copy[32];
        line("path"); str(cases[i]);
        strcpy(copy, cases[i]);
        str(dirname(copy));
        strcpy(copy, cases[i]);
        str(__xpg_basename(copy));
        strcpy(copy, cases[i]);
        str(basename(copy));
    }
    line("dirname null"); str(dirname(NULL)); str(__xpg_basename(NULL));
}

static void misc(void)
{
    static const char *versions[] = { "a1", "a01", "a10", "a9", "a", "a1.5", "a1.10", "000", "00", "01" };
    line("strverscmp");
    for (int i = 0; i < 10; i++)
        for (int j = 0; j < 10; j++) sign(strverscmp(versions[i], versions[j]));
    line("rpmatch"); field(rpmatch("y")); field(rpmatch("Yes")); field(rpmatch("n")); field(rpmatch("maybe"));

    srand(42);
    line("rand"); field(rand()); field(rand()); field(rand());
    unsigned seed = 7;
    line("rand_r"); field(rand_r(&seed)); field(rand_r(&seed)); field(seed);
    srandom(9);
    line("random"); field(random()); field(random());
    srand48(5);
    line("drand48"); field((long long)(drand48() * 1e9)); field(lrand48()); field(mrand48());
    unsigned short state[3] = { 1, 2, 3 };
    line("erand48"); field((long long)(erand48(state) * 1e9)); field(nrand48(state)); field(jrand48(state)); field(state[0]);
    unsigned short seed48_value[3] = { 4, 5, 6 };
    unsigned short *previous = seed48(seed48_value);
    line("seed48"); field(previous != NULL); field(lrand48());
    unsigned short parameters[7] = { 1, 2, 3, 4, 5, 6, 7 };
    lcong48(parameters);
    line("lcong48"); field(lrand48());

    line("arc4random_uniform"); field(arc4random_uniform(1)); field(arc4random_uniform(0)); field(arc4random_uniform(10) < 10);
    unsigned char entropy[300] = { 0 };
    line("getentropy"); field(getentropy(entropy, 16)); field(getentropy(entropy, 300)); error_number();
    arc4random_buf(entropy, 32);
    int nonzero = 0;
    for (int i = 0; i < 32; i++) nonzero |= entropy[i];
    line("arc4random_buf"); field(nonzero != 0);
    char secret[8] = "secret!";
    line("memset_explicit"); field(memset_explicit(secret, 'x', 3) == secret); str(secret);

    line("strerrorname_np"); str(strerrorname_np(ENOENT)); str(strerrorname_np(EAGAIN)); field(strerrorname_np(9999) == NULL);
    line("sigabbrev_np"); str(sigabbrev_np(2)); str(sigabbrev_np(15)); field(sigabbrev_np(999) == NULL);
    char path[256];
    line("confstr"); field(confstr(_CS_PATH, path, sizeof path)); str(path); field(confstr(_CS_PATH, path, 4)); str(path);
    field(confstr(_CS_PATH, NULL, 0)); field(confstr(-1, path, sizeof path)); error_number();
    line("gnu_get_libc_version"); field(strlen(gnu_get_libc_version()) > 0); str(gnu_get_libc_release());
    line("getauxval"); field(getauxval(AT_PAGESZ)); field(getauxval(AT_UID) == getuid()); field(getauxval(123456)); error_number();
    struct timespec now;
    line("timespec_get"); field(timespec_get(&now, TIME_UTC)); field(now.tv_sec > 1600000000); field(timespec_get(&now, 99));
    line("getdtablesize"); field(getdtablesize() > 0);
    line("euidaccess"); field(euidaccess(directory, W_OK)); field(eaccess("/no/such/path", R_OK)); error_number();
    char *canonical = canonicalize_file_name("/.//usr/../");
    line("canonicalize_file_name"); str(canonical);
    free(canonical);
    line("canonicalize missing"); field(canonicalize_file_name("/no/such/path") == NULL); error_number();

    struct tm parsed;
    memset(&parsed, 0, sizeof parsed);
    const char *input = "2024-03-05 10:20:30 trailing";
    char *end = strptime(input, "%Y-%m-%d %H:%M:%S", &parsed);
    line("strptime"); field(end - input); field(parsed.tm_year); field(parsed.tm_mon); field(parsed.tm_mday);
    field(parsed.tm_hour); field(parsed.tm_min); field(parsed.tm_sec); field(parsed.tm_wday); field(parsed.tm_yday);
    memset(&parsed, 0, sizeof parsed);
    end = strptime("Tue, 05 Mar 2024 +0130", "%a, %d %b %Y %z", &parsed);
    line("strptime zone"); field(end != NULL); field(parsed.tm_gmtoff); field(parsed.tm_mon);
    line("strptime fails"); field(strptime("nope", "%Y", &parsed) == NULL);

    line("error_message_count"); field(error_message_count);
    unsigned before = error_message_count;
    error_one_per_line = 1;
    FILE *saved = stderr;
    stderr = fopen("/dev/null", "w");
    error(0, ENOENT, "a message %d", 1);
    error_at_line(0, 0, "file.c", 3, "first");
    error_at_line(0, 0, "file.c", 3, "repeated");
    error_at_line(0, 0, "file.c", 4, "other");
    fclose(stderr);
    stderr = saved;
    error_one_per_line = 0;
    field(error_message_count - before);
}

#define obstack_chunk_alloc malloc
#define obstack_chunk_free free

static void obstacks(void)
{
    struct obstack stack;
    line("obstack_init"); field(obstack_init(&stack));
    char *first = obstack_copy0(&stack, "first", 5);
    line("obstack_copy0"); str(first); field(obstack_object_size(&stack));
    obstack_grow(&stack, "abc", 3);
    obstack_1grow(&stack, 'd');
    obstack_grow0(&stack, "ef", 2);
    char *grown = obstack_finish(&stack);
    line("obstack_grow"); str(grown); field(_obstack_allocated_p(&stack, grown)); field(_obstack_allocated_p(&stack, out));
    char *pieces[200];
    char piece[16];
    for (int i = 0; i < 200; i++) {
        snprintf(piece, sizeof piece, "piece%d", i);
        pieces[i] = obstack_copy0(&stack, piece, strlen(piece));
    }
    line("obstack chunks"); str(pieces[0]); str(pieces[199]); field(obstack_memory_used(&stack) > 4000);
    int intact = 1;
    for (int i = 0; i < 200; i++) {
        snprintf(piece, sizeof piece, "piece%d", i);
        intact &= strcmp(pieces[i], piece) == 0;
    }
    field(intact);
    obstack_blank(&stack, 5000);
    char *big = obstack_finish(&stack);
    memset(big, 'z', 5000);
    line("obstack big"); field(obstack_memory_used(&stack) > 9000); field(_obstack_allocated_p(&stack, big + 4999));
    line("obstack_printf"); field(obstack_printf(&stack, "%s-%d", "num", 42)); obstack_1grow(&stack, 0); str(obstack_finish(&stack));
    obstack_free(&stack, pieces[100]);
    line("obstack_free"); str(pieces[99]); field(_obstack_allocated_p(&stack, pieces[99])); field(obstack_object_size(&stack));
    char *after = obstack_copy0(&stack, "after", 5);
    field(after == pieces[100]);
    obstack_free(&stack, first);
    line("obstack_free first"); field(obstack_memory_used(&stack) < 5000);
    obstack_free(&stack, NULL);
    line("obstack done"); field(obstack_exit_failure);
}

static int not_dot(const struct dirent *entry) { return entry->d_name[0] != '.'; }

static void scans(void)
{
    mkdir(in_dir("scan"), 0700);
    make_file("scan/file10", "");
    make_file("scan/file9", "");
    make_file("scan/File2", "");
    make_file("scan/.hidden", "");
    struct dirent **list;
    int count = scandir(in_dir("scan"), &list, not_dot, alphasort);
    line("scandir alphasort"); field(count);
    for (int i = 0; i < count; i++) { str(list[i]->d_name); free(list[i]); }
    free(list);
    count = scandir(in_dir("scan"), &list, NULL, versionsort);
    line("scandir versionsort"); field(count);
    for (int i = 0; i < count; i++) { str(list[i]->d_name); free(list[i]); }
    free(list);
    line("scandir missing"); field(scandir(in_dir("no-such-dir"), &list, NULL, NULL)); error_number();
}

static int wait_for(pid_t pid)
{
    int status;
    if (waitpid(pid, &status, 0) != pid) return -1;
    return WIFEXITED(status) ? WEXITSTATUS(status) : 1000 + WTERMSIG(status);
}

static void children(void)
{
    char *exits[] = { "sh", "-c", "exit 3", NULL };
    pid_t pid;
    line("posix_spawnp"); field(posix_spawnp(&pid, "sh", NULL, NULL, exits, environ)); field(wait_for(pid));

    posix_spawn_file_actions_t actions;
    posix_spawn_file_actions_init(&actions);
    posix_spawn_file_actions_addopen(&actions, 1, in_dir("spawned.txt"), O_WRONLY | O_CREAT | O_TRUNC, 0600);
    posix_spawn_file_actions_adddup2(&actions, 1, 2);
    posix_spawn_file_actions_addchdir_np(&actions, directory);
    char *echoes[] = { "sh", "-c", "echo out; echo err >&2; pwd >/dev/null; echo $FIL_RUST_SPAWNED", NULL };
    char *environment[] = { "FIL_RUST_SPAWNED=from-env", "PATH=/bin:/usr/bin", NULL };
    char *sh = getenv("FIL_RUST_SH");
    line("posix_spawn actions"); field(posix_spawn(&pid, sh ? sh : "/bin/sh", &actions, NULL, echoes, environment)); field(wait_for(pid));
    posix_spawn_file_actions_destroy(&actions);
    FILE *file = fopen(in_dir("spawned.txt"), "r");
    char spawned[64] = "";
    fread(spawned, 1, sizeof spawned - 1, file);
    fclose(file);
    str(spawned);
    line("posix_spawn addclose bad"); posix_spawn_file_actions_init(&actions); field(posix_spawn_file_actions_addclose(&actions, -1));
    posix_spawn_file_actions_destroy(&actions);

    posix_spawnattr_t attributes;
    short flags;
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    line("posix_spawnattr"); field(posix_spawnattr_init(&attributes)); field(posix_spawnattr_setflags(&attributes, POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_SETPGROUP));
    field(posix_spawnattr_getflags(&attributes, &flags)); field(flags);
    field(posix_spawnattr_setsigmask(&attributes, &mask)); sigemptyset(&mask); field(posix_spawnattr_getsigmask(&attributes, &mask)); field(sigismember(&mask, SIGUSR1));
    pid_t group;
    field(posix_spawnattr_setpgroup(&attributes, 0)); field(posix_spawnattr_getpgroup(&attributes, &group)); field(group);
    char *masked[] = { "sh", "-c", "kill -USR1 $$; exit 4", NULL };
    line("posix_spawnp attributes"); field(posix_spawnp(&pid, "sh", NULL, &attributes, masked, environ)); field(wait_for(pid));
    posix_spawnattr_destroy(&attributes);
    line("posix_spawnp missing"); field(posix_spawnp(&pid, "/no/such/program", NULL, NULL, exits, environ));

    line("system"); field(WEXITSTATUS(system("exit 5"))); field(system(NULL) != 0);

    pid = fork();
    if (pid == 0) {
        execlp("sh", "sh", "-c", "exit 6", (char *)NULL);
        _exit(100);
    }
    line("execlp"); field(wait_for(pid));
    pid = fork();
    if (pid == 0) {
        char *child_environment[] = { "VALUE=7", NULL };
        execle(sh ? sh : "/bin/sh", "sh", "-c", "exit $VALUE", (char *)NULL, child_environment);
        _exit(100);
    }
    line("execle"); field(wait_for(pid));
    pid = fork();
    if (pid == 0) {
        char *child_arguments[] = { "sh", "-c", "exit 8", NULL };
        execvp("sh", child_arguments);
        _exit(100);
    }
    line("execvp"); field(wait_for(pid));
    pid = fork();
    if (pid == 0) {
        execl("/no/such/program", "x", (char *)NULL);
        _exit(errno);
    }
    line("execl missing"); field(wait_for(pid));
}

void write_transcript(const char *where)
{
    used = 0;
    snprintf(directory, sizeof directory, "%s", where);
    mkdir(directory, 0700);
    catalogs();
    names();
    users();
    terminals();
    patterns();
    charsets();
    options();
    scanning();
    temporary();
    paths();
    misc();
    obstacks();
    scans();
    children();
    text("\n");
}

/* Misuse, each run in a process of its own. */

int regex_never_compiled(void)
{
    regex_t regex;
    memset(&regex, 0, sizeof regex);
    return regexec(&regex, "a", 0, NULL, 0);
}

int regex_after_free(void)
{
    regex_t regex;
    regcomp(&regex, "a", 0);
    regfree(&regex);
    return regexec(&regex, "a", 0, NULL, 0);
}

int iconv_made_up(void)
{
    char buffer[8], *in = buffer, *at = buffer;
    size_t left = 0, room = 8;
    return (int)iconv((iconv_t)buffer, &in, &left, &at, &room);
}

int iconv_after_close(void)
{
    iconv_t descriptor = iconv_open("UTF-8", "ASCII");
    iconv_close(descriptor);
    return iconv_close(descriptor);
}

int spawn_actions_never_initialized(void)
{
    posix_spawn_file_actions_t actions;
    memset(&actions, 0, sizeof actions);
    return posix_spawn_file_actions_addclose(&actions, 3);
}

int obstack_free_foreign(void)
{
    struct obstack stack;
    obstack_init(&stack);
    obstack_alloc(&stack, 16);
    obstack_free(&stack, out);
    return 0;
}

int glob_result_overrun(void)
{
    glob_t found;
    glob("/", 0, NULL, &found);
    return found.gl_pathv[found.gl_pathc + 1] != NULL;
}

int iconv_output_too_long(void)
{
    iconv_t descriptor = iconv_open("UTF-8", "ASCII");
    char input[4] = "abcd", *output = malloc(8), *in = input, *at = output;
    size_t left = 4, room = 4096;
    return (int)iconv(descriptor, &in, &left, &at, &room);
}

int exec_list_unterminated(void)
{
    return execl("/bin/true", "true", "no-null");
}
