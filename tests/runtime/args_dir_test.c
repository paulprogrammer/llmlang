#include "common.h"
#include "test_util.h"
#include <sys/stat.h>

extern long llm_write(long handle, long s);

static void test_direct_argv(void) {
    char* fake_argv[] = {"myprog", "-v", "--out=a.txt", "input.llm", NULL};
    llm_args_init(4, fake_argv);

    CHECK(args_count() == 4, "args_count should be 4");
    long prog = args_program();
    CHECK_STR(prog, "myprog", "args_program");
    llm_drop(prog);

    long a1 = args_get(1);
    CHECK_STR(a1, "-v", "args_get(1)");
    CHECK(llm_error_code() == 0, "args_get valid clears error");
    llm_drop(a1);

    long a3 = args_get(3);
    CHECK_STR(a3, "input.llm", "args_get(3)");
    llm_drop(a3);

    long oob = args_get(4);
    CHECK_STR(oob, "", "args_get oob returns empty");
    CHECK(llm_error_code() == 400, "args_get oob sets 400");
    llm_drop(oob);

    long neg = args_get(-1);
    CHECK_STR(neg, "", "args_get neg returns empty");
    CHECK(llm_error_code() == 400, "args_get neg sets 400");
    llm_drop(neg);
}

static void test_getopt_iterative_and_long(void) {
    long p = args_parser_from(
        (long)":vho:c::",
        (long)"-vv\n-ofile.txt\n--output\nout2.txt\n--color=always\n-cauto\n-c\n--color\npos1\n-\n--\n--not-an-opt\npos2");
    CHECK(p != 0, "parser_from with leading ':' allocated");
    CHECK(args_add_opt(p, (long)"", (long)"output", 1) == 1, "add long-only output");
    CHECK(args_add_opt(p, (long)"", (long)"color", 2) == 1, "add long-only optional color");

    long k = args_next(p);
    CHECK_STR(k, "v", "first -v");
    llm_drop(k);

    k = args_next(p);
    CHECK_STR(k, "v", "second -v");
    llm_drop(k);

    k = args_next(p);
    long v = args_value(p);
    CHECK_STR(k, "o", "-o");
    CHECK_STR(v, "file.txt", "-o attached value");
    llm_drop(k);
    llm_drop(v);

    k = args_next(p);
    v = args_value(p);
    CHECK_STR(k, "output", "--output");
    CHECK_STR(v, "out2.txt", "--output next-token value");
    llm_drop(k);
    llm_drop(v);

    k = args_next(p);
    v = args_value(p);
    CHECK_STR(k, "color", "--color=always");
    CHECK_STR(v, "always", "--color=always value");
    llm_drop(k);
    llm_drop(v);

    k = args_next(p);
    v = args_value(p);
    CHECK_STR(k, "c", "-cauto attached optional");
    CHECK_STR(v, "auto", "-cauto value");
    llm_drop(k);
    llm_drop(v);

    k = args_next(p);
    v = args_value(p);
    CHECK_STR(k, "c", "-c optional without attached");
    CHECK_STR(v, "", "-c optional empty value");
    llm_drop(k);
    llm_drop(v);

    k = args_next(p);
    v = args_value(p);
    CHECK_STR(k, "color", "--color optional without '='");
    CHECK_STR(v, "", "--color without '=' does not consume pos1");
    llm_drop(k);
    llm_drop(v);

    k = args_next(p);
    CHECK_STR(k, "", "end of options");
    CHECK(llm_error_code() == 0, "clean end clears error");
    llm_drop(k);

    CHECK(args_pos_count(p) == 4, "4 positionals (pos1, -, --not-an-opt, pos2)");
    long p0 = args_pos(p, 0);
    long p1 = args_pos(p, 1);
    long p2 = args_pos(p, 2);
    long p3 = args_pos(p, 3);
    CHECK_STR(p0, "pos1", "pos 0");
    CHECK_STR(p1, "-", "pos 1");
    CHECK_STR(p2, "--not-an-opt", "pos 2 after --");
    CHECK_STR(p3, "pos2", "pos 3 after --");
    llm_drop(p0);
    llm_drop(p1);
    llm_drop(p2);
    llm_drop(p3);

    long oob_neg = args_pos(p, -1);
    CHECK_STR(oob_neg, "", "args_pos(-1) returns empty");
    CHECK(llm_error_code() == 400, "args_pos(-1) sets 400");
    llm_drop(oob_neg);

    long oob_hi = args_pos(p, 99);
    CHECK_STR(oob_hi, "", "args_pos(99) returns empty");
    CHECK(llm_error_code() == 400, "args_pos(99) sets 400");
    llm_drop(oob_hi);

    llm_drop(p);
}

static void test_oneshot_add_arg_and_errors(void) {
    char* fake_argv[] = {"tool", "-vv", "--port=8080", "src.llm", "--verbose", "dst.llm", NULL};
    llm_args_init(6, fake_argv);

    long p = args_parser((long)"");
    CHECK(p != 0, "parser from process argv");
    CHECK(args_add_opt(p, (long)"v", (long)"verbose", 0) == 1, "add -v/--verbose");
    CHECK(args_add_opt(p, (long)"p", (long)"port", 1) == 1, "add -p/--port");
    CHECK(args_add_opt(p, (long)"h", (long)"host", 1) == 1, "add -h/--host");

    // add_opt validation error paths
    CHECK(args_add_opt(p, (long)"v", (long)"dup", 0) == 0 && llm_error_code() == 400, "dup short rejected");
    CHECK(args_add_opt(p, (long)"x", (long)"port", 1) == 0 && llm_error_code() == 400, "dup long rejected");
    CHECK(args_add_opt(p, (long)"z", (long)"badarg", 3) == 0 && llm_error_code() == 400, "has_arg=3 rejected");
    CHECK(args_add_opt(p, (long)"z", (long)"badarg", -1) == 0 && llm_error_code() == 400, "has_arg=-1 rejected");
    CHECK(args_add_opt(p, (long)"ab", (long)"", 0) == 0 && llm_error_code() == 400, "multi-char short rejected");
    CHECK(args_add_opt(p, (long)"", (long)"bad=name", 0) == 0 && llm_error_code() == 400, "'=' in long rejected");
    CHECK(args_add_opt(p, (long)"", (long)"bad name", 0) == 0 && llm_error_code() == 400, "space in long rejected");
    CHECK(args_add_opt(p, (long)"", (long)"", 0) == 0 && llm_error_code() == 400, "empty both rejected");

    CHECK(args_parse(p) == 1, "parse succeeds");
    CHECK(args_has(p, (long)"v") == 1, "has short v");
    CHECK(args_has(p, (long)"verbose") == 1, "has long verbose");
    CHECK(args_opt_count(p, (long)"verbose") == 3, "verbose count == 3");
    CHECK(args_has(p, (long)"host") == 0, "host not set");

    long port = args_get_opt(p, (long)"p");
    CHECK_STR(port, "8080", "get_opt by short alias");
    llm_drop(port);

    long host = args_get_opt_or(p, (long)"host", (long)"127.0.0.1");
    CHECK_STR(host, "127.0.0.1", "get_opt_or fallback");
    llm_drop(host);

    CHECK(args_pos_count(p) == 2, "2 positionals");
    long pos0 = args_pos(p, 0);
    long pos1 = args_pos(p, 1);
    CHECK_STR(pos0, "src.llm", "pos 0");
    CHECK_STR(pos1, "dst.llm", "pos 1");
    llm_drop(pos0);
    llm_drop(pos1);
    llm_drop(p);

    // Lossless add_arg with embedded newline and empty string
    long nl_p = args_parser_from((long)"", (long)"");
    CHECK(nl_p != 0, "empty parser_from allocated");
    CHECK(args_add_opt(nl_p, (long)"q", (long)"query", 1) == 1, "add query opt");
    CHECK(args_add_opt(nl_p, (long)"m", (long)"msg", 1) == 1, "add msg opt");
    CHECK(args_add_arg(nl_p, (long)"--query") == 1, "add --query");
    CHECK(args_add_arg(nl_p, (long)"SELECT *\nFROM t") == 1, "add multiline value");
    CHECK(args_add_arg(nl_p, (long)"--msg") == 1, "add --msg");
    CHECK(args_add_arg(nl_p, (long)"") == 1, "add empty value");
    CHECK(args_add_arg(nl_p, (long)"line1\nline2") == 1, "add multiline pos");
    CHECK(args_parse(nl_p) == 1, "multiline add_arg parse succeeds");
    long qv = args_get_opt(nl_p, (long)"query");
    CHECK_STR(qv, "SELECT *\nFROM t", "multiline opt value preserved");
    llm_drop(qv);
    long mv = args_get_opt_or(nl_p, (long)"msg", (long)"fallback");
    CHECK_STR(mv, "", "explicit empty string overrides fallback");
    llm_drop(mv);
    CHECK(args_pos_count(nl_p) == 1, "1 multiline positional");
    long mp = args_pos(nl_p, 0);
    CHECK_STR(mp, "line1\nline2", "multiline pos preserved");
    llm_drop(mp);
    llm_drop(nl_p);

    // parser_from preserves empty string value between newlines
    long emp = args_parser_from((long)"m:", (long)"-m\n\npos");
    CHECK(args_parse(emp) == 1, "parser_from empty value parses");
    long emv = args_get_opt_or(emp, (long)"m", (long)"fb");
    CHECK_STR(emv, "", "parser_from empty value preserved");
    llm_drop(emv);
    CHECK(args_pos_count(emp) == 1, "parser_from trailing pos");
    llm_drop(emp);

    // Invalid optstring
    CHECK(args_parser_from((long)"!@", (long)"") == 0 && llm_error_code() == 400, "invalid spec rejected");

    // Unknown option error
    long bad1 = args_parser_from((long)"v", (long)"--bogus");
    CHECK(args_parse(bad1) == 0, "unknown option fails parse");
    CHECK(llm_error_code() == 400, "unknown option sets 400");
    long bad_opt = args_opt(bad1);
    CHECK_STR(bad_opt, "--bogus", "offending opt recorded");
    llm_drop(bad_opt);
    llm_drop(bad1);

    // Unexpected value on long flag (--verbose=1)
    long bad_flag = args_parser_from((long)"", (long)"--verbose=1");
    CHECK(args_add_opt(bad_flag, (long)"v", (long)"verbose", 0) == 1, "add verbose flag");
    long ftok = args_next(bad_flag);
    CHECK_STR(ftok, "?", "unexpected value on flag returns '?'");
    CHECK(llm_error_code() == 400, "unexpected value sets 400");
    llm_drop(ftok);
    llm_drop(bad_flag);

    // Missing required argument error (short and long)
    long bad2 = args_parser_from((long)"o:", (long)"-o");
    long tok = args_next(bad2);
    CHECK_STR(tok, ":", "missing required short arg returns ':'");
    CHECK(llm_error_code() == 400, "missing short arg sets 400");
    llm_drop(tok);
    llm_drop(bad2);

    long bad3 = args_parser_from((long)"", (long)"--port");
    CHECK(args_add_opt(bad3, (long)"p", (long)"port", 1) == 1, "add port");
    long ltok = args_next(bad3);
    CHECK_STR(ltok, ":", "missing required long arg returns ':'");
    CHECK(llm_error_code() == 400, "missing long arg sets 400");
    llm_drop(ltok);
    llm_drop(bad3);

    // Handle type confusion & null handle rejection
    long wrong_h = io_stdin();
    CHECK(args_parse(0) == 0 && llm_error_code() == 400, "null handle rejected");
    CHECK(args_parse(wrong_h) == 0 && llm_error_code() == 400, "file handle rejected by args_parse");
    CHECK(args_add_arg(wrong_h, (long)"x") == 0 && llm_error_code() == 400, "file handle rejected by args_add_arg");
    CHECK(args_add_opt(wrong_h, (long)"x", (long)"", 0) == 0 && llm_error_code() == 400, "file handle rejected by args_add_opt");
    long wn = args_next(wrong_h);
    CHECK_STR(wn, "", "wrong handle next returns empty");
    CHECK(llm_error_code() == 400, "wrong handle next sets 400");
    llm_drop(wn);
}

static void test_dir_and_entry_io(void) {
    char root_tpl[] = "/tmp/llm_dir_test_XXXXXX";
    char* root = mkdtemp(root_tpl);
    CHECK(root != NULL, "mkdtemp succeeded");
    if (!root) return;

    // Single-level io_mkdir + 409/404 errors
    char single_dir[256];
    snprintf(single_dir, sizeof(single_dir), "%s/single", root);
    CHECK(io_mkdir((long)single_dir) == 1, "io_mkdir creates single dir");
    CHECK(io_mkdir((long)single_dir) == 0 && llm_error_code() == 409, "io_mkdir existing fails 409");
    char missing_parent[256];
    snprintf(missing_parent, sizeof(missing_parent), "%s/no_such_parent/child", root);
    CHECK(io_mkdir((long)missing_parent) == 0 && llm_error_code() == 404, "io_mkdir missing parent fails 404");
    CHECK(io_rmdir((long)single_dir) == 1, "cleanup single_dir");

    char nested[256];
    snprintf(nested, sizeof(nested), "%s/a/b/c", root);
    CHECK(io_mkdir_all((long)nested) == 1, "mkdir_all creates nested dirs");
    CHECK(io_mkdir_all((long)nested) == 1, "mkdir_all is idempotent");
    CHECK(io_exists((long)nested) == 1, "nested exists");
    CHECK(io_is_dir((long)nested) == 1, "nested is_dir");
    CHECK(io_is_file((long)nested) == 0, "nested is not file");

    char file_a[256];
    char file_b[256];
    char link_a[256];
    char broken_link[256];
    snprintf(file_a, sizeof(file_a), "%s/hello.txt", root);
    snprintf(file_b, sizeof(file_b), "%s/renamed.txt", root);
    snprintf(link_a, sizeof(link_a), "%s/link.txt", root);
    snprintf(broken_link, sizeof(broken_link), "%s/broken.txt", root);

    long fh = file_open((long)file_a, (long)"w");
    CHECK(fh != 0, "file_open for write");
    llm_write(fh, (long)"hello world");
    file_close(fh);
    llm_drop(fh);

    // mkdir_all over an existing regular file (leaf and intermediate) fails with 409
    CHECK(io_mkdir_all((long)file_a) == 0 && llm_error_code() == 409, "mkdir_all over file leaf fails 409");
    char under_file[280];
    snprintf(under_file, sizeof(under_file), "%s/child", file_a);
    CHECK(io_mkdir_all((long)under_file) == 0 && llm_error_code() == 409, "mkdir_all through file fails 409");

    // dir_open on a regular file fails with 400 (ENOTDIR)
    CHECK(io_dir_open((long)file_a) == 0 && llm_error_code() == 400, "dir_open on file fails 400");

    CHECK(io_exists((long)file_a) == 1, "file_a exists");
    CHECK(io_is_file((long)file_a) == 1, "file_a is_file");
    CHECK(io_is_dir((long)file_a) == 0, "file_a is not dir");
    CHECK(io_file_size((long)file_a) == 11, "file_a size == 11");
    CHECK(io_file_mtime((long)file_a) > LLM_TAI_OFFSET, "file_a mtime is TAI64");

    CHECK(symlink(file_a, link_a) == 0, "symlink created");
    CHECK(io_is_symlink((long)link_a) == 1, "link_a is_symlink");

    // Broken symlink: exists==1, is_symlink==1, is_file==0, is_dir==0
    CHECK(symlink("/tmp/llmlang_nonexistent_target_99999", broken_link) == 0, "broken symlink created");
    CHECK(io_exists((long)broken_link) == 1, "broken symlink exists");
    CHECK(io_is_symlink((long)broken_link) == 1, "broken symlink is_symlink");
    CHECK(io_is_file((long)broken_link) == 0, "broken symlink is not file");
    CHECK(io_is_dir((long)broken_link) == 0, "broken symlink is not dir");
    CHECK(io_remove((long)broken_link) == 1, "remove broken symlink");

    // Iterate directory with trailing slash to verify no double slash in entry_path
    char root_slash[260];
    snprintf(root_slash, sizeof(root_slash), "%s/", root);
    long dh = io_dir_open((long)root_slash);
    CHECK(dh != 0, "dir_open with trailing slash succeeded");

    // Entry accessors before first dir_next return safe defaults and set 400
    long pre_name = io_entry_name(dh);
    CHECK_STR(pre_name, "", "entry_name before dir_next returns empty");
    CHECK(llm_error_code() == 400, "entry_name before dir_next sets 400");
    llm_drop(pre_name);
    CHECK(io_entry_size(dh) == -1 && llm_error_code() == 400, "entry_size before dir_next returns -1");

    int seen_file = 0, seen_dir = 0, seen_link = 0, total = 0;
    while (io_dir_next(dh)) {
        total++;
        long name = io_entry_name(dh);
        long path = io_entry_path(dh);
        long ty = io_entry_type(dh);
        CHECK(strstr((const char*)path, "//") == NULL, "entry_path has no double slash");
        if (strcmp((const char*)name, "hello.txt") == 0) {
            seen_file = 1;
            CHECK(io_entry_is_file(dh) == 1, "hello.txt is_file");
            CHECK_STR(ty, "file", "hello.txt type");
            CHECK(io_entry_size(dh) == 11, "hello.txt entry_size == 11");
            CHECK(io_entry_mtime(dh) > LLM_TAI_OFFSET, "hello.txt entry_mtime TAI64");
            CHECK_STR(path, file_a, "hello.txt entry_path");
        } else if (strcmp((const char*)name, "a") == 0) {
            seen_dir = 1;
            CHECK(io_entry_is_dir(dh) == 1, "a is_dir");
            CHECK_STR(ty, "dir", "a type");
        } else if (strcmp((const char*)name, "link.txt") == 0) {
            seen_link = 1;
            CHECK(io_entry_is_symlink(dh) == 1, "link.txt is_symlink");
            CHECK_STR(ty, "symlink", "link.txt type");
        }
        llm_drop(name);
        llm_drop(path);
        llm_drop(ty);
    }
    CHECK(llm_error_code() == 0, "dir_next EOF clears error");
    CHECK(total == 3, "saw 3 entries (excluding . and ..)");
    CHECK(seen_file && seen_dir && seen_link, "saw file, dir, and symlink");

    // dir_next after dir_close sets 400
    io_dir_close(dh);
    CHECK(io_dir_next(dh) == 0 && llm_error_code() == 400, "dir_next after dir_close sets 400");
    llm_drop(dh);

    // Type confusion: passing args parser handle to io_dir_next fails with 400
    long ap = args_parser_from((long)"", (long)"");
    CHECK(io_dir_next(ap) == 0 && llm_error_code() == 400, "args handle rejected by io_dir_next");
    llm_drop(ap);

    // cwd + chdir (save & restore)
    long orig_cwd = io_cwd();
    CHECK(strlen((const char*)orig_cwd) > 0, "orig cwd non-empty");
    CHECK(io_chdir((long)root) == 1, "chdir into temp root");
    CHECK(io_chdir((long)"/tmp/llmlang_no_such_dir_99999") == 0 && llm_error_code() == 404, "chdir missing dir sets 404");
    CHECK(io_chdir(orig_cwd) == 1, "restore orig cwd");
    llm_drop(orig_cwd);

    // Rename, remove, rmdir + missing-path 404 checks
    CHECK(io_rename((long)file_a, (long)file_b) == 1, "rename succeeded");
    CHECK(io_exists((long)file_a) == 0, "old file gone");
    CHECK(io_exists((long)file_b) == 1, "new file exists");
    CHECK(io_rename((long)"/tmp/llmlang_missing_src_99999", (long)file_a) == 0 && llm_error_code() == 404, "rename missing sets 404");
    CHECK(io_remove((long)"/tmp/llmlang_missing_rm_99999") == 0 && llm_error_code() == 404, "remove missing sets 404");
    CHECK(io_file_size((long)"/tmp/llmlang_missing_sz_99999") == -1 && llm_error_code() == 404, "file_size missing sets 404");
    CHECK(io_file_mtime((long)"/tmp/llmlang_missing_mt_99999") == 0 && llm_error_code() == 404, "file_mtime missing sets 404");

    CHECK(io_remove((long)link_a) == 1, "remove symlink");
    CHECK(io_remove((long)file_b) == 1, "remove file_b");

    // rmdir non-empty fails with 409
    char dir_a[256], dir_ab[256];
    snprintf(dir_a, sizeof(dir_a), "%s/a", root);
    snprintf(dir_ab, sizeof(dir_ab), "%s/a/b", root);
    CHECK(io_rmdir((long)dir_a) == 0, "rmdir non-empty fails");
    CHECK(llm_error_code() == 409, "rmdir non-empty sets 409");

    CHECK(io_rmdir((long)nested) == 1, "rmdir c");
    CHECK(io_rmdir((long)dir_ab) == 1, "rmdir b");
    CHECK(io_rmdir((long)dir_a) == 1, "rmdir a");
    CHECK(io_rmdir((long)root) == 1, "rmdir root");
    CHECK(io_exists((long)root) == 0, "root removed");

    // Non-existent dir returns 0 with 404
    CHECK(io_dir_open((long)"/tmp/does_not_exist_llmlang_99999") == 0, "missing dir fails");
    CHECK(llm_error_code() == 404, "missing dir sets 404");
}

int main(void) {
    RUN(test_direct_argv);
    RUN(test_getopt_iterative_and_long);
    RUN(test_oneshot_add_arg_and_errors);
    RUN(test_dir_and_entry_io);
    TEST_EXIT();
}
