// core-fd-handles, core-component-abi (type registry) and core-bytes tests.
#include "common.h"
#include "test_util.h"
#include "db.h"
#include <fcntl.h>
#include <sys/resource.h>

long llm_write(long handle, long s);
long llm_read(long handle);

long bytes_from_str(long s);
long bytes_to_str(long b);
long bytes_len(long b);
long bytes_at(long b, long idx);
long bytes_slice(long b, long off, long len);
long bytes_concat(long a, long b);
long bytes_eq(long a, long b);
long bytes_find(long hay, long needle);
long bytes_rfind(long hay, long needle);
long bytes_b64url(long b);
long bytes_b64(long b);
long bytes_from_b64url(long s);
long bytes_from_b64(long s);
long bytes_hex(long b);
long bytes_from_hex(long s);
long bytes_read_file(long path, long max_len);
long bytes_write_file(long path, long b);

typedef struct {
    unsigned char pad[LLM_RT_PREFIX - sizeof(LlmRtHeader)];
    LlmRtHeader hdr;
    char data[256];
} StaticTestStr;

// Materialize C strings with an immortal LlmRtHeader prefix, mirroring
// compiler-emitted string constants (gen_string_constant).
static long reg_str(const char* s) {
    static _Alignas(16) StaticTestStr pool[128];
    static const char* src[128];
    static size_t n = 0;
    for (size_t i = 0; i < n; i++) {
        if (src[i] == s) return (long)pool[i].data;
    }
    if (n >= 128) abort();
    size_t len = strlen(s);
    if (len >= sizeof(pool[n].data)) abort();
    pool[n].hdr.magic = LLM_RT_MAGIC;
    pool[n].hdr.type = RT_TYPE_STRING;
    atomic_store(&pool[n].hdr.ref_cnt, LLM_RT_IMMORTAL);
    memcpy(pool[n].data, s, len + 1);
    src[n] = s;
    return (long)pool[n++].data;
}

// --- core-fd-handles ---------------------------------------------------------

static void test_io_handles_and_file_write(void) {
    char path[] = "/tmp/llm_fd_testXXXXXX";
    int fd = mkstemp(path);
    CHECK(fd >= 0, "mkstemp");
    close(fd);

    long path_v = reg_str(path);
    long mode_v = reg_str("w");
    long fh = llm_file_open(path_v, mode_v);
    CHECK(fh != 0, "llm_file_open");
    CHECK(llm_rt_is_type(fh, RT_TYPE_FILE), "file handle has RT_TYPE_FILE");
    long n = llm_write(fh, reg_str("audit: payment captured\n"));
    CHECK(n == 24, "write via file handle returned %ld", n);
    file_close(fh);
    llm_drop(fh);

    FILE* f = fopen(path, "r");
    char buf[64] = {0};
    CHECK(f && fgets(buf, sizeof(buf), f), "read back");
    CHECK_STR(buf, "audit: payment captured\n", "file handle content");
    if (f) fclose(f);
    unlink(path);

    long in_h = io_stdin();
    long out_h = io_stdout();
    long err_h = io_stderr();
    CHECK(llm_rt_is_type(in_h, RT_TYPE_FILE), "io_stdin is RT_TYPE_FILE");
    CHECK(llm_rt_is_type(out_h, RT_TYPE_FILE), "io_stdout is RT_TYPE_FILE");
    CHECK(llm_rt_is_type(err_h, RT_TYPE_FILE), "io_stderr is RT_TYPE_FILE");
    CHECK(llm_dup(in_h) == in_h && llm_dup(out_h) == out_h, "dup on stdio handles is identity");
    file_close(in_h);
    llm_drop(in_h);
    llm_drop(out_h);
    llm_drop(err_h);
    CHECK(llm_rt_is_type(in_h, RT_TYPE_FILE), "immortal stdio survives close and drop");

    // llm_drop / llm_dup on null (0) are no-ops; immortal static strings carry their header.
    llm_drop(0);
    CHECK(llm_dup(0) == 0, "dup on null is 0");
    CHECK(llm_rt_header(0) == NULL, "null has no header");
    CHECK(llm_rt_probe(0) == -1, "probe on null is -1");
    long lit = reg_str("immortal-literal");
    CHECK(llm_rt_is_type(lit, RT_TYPE_STRING), "immortal literal has RT_TYPE_STRING");
    CHECK(llm_dup(lit) == lit, "dup on immortal literal is identity");
    llm_drop(lit);
    LlmRtHeader* lit_hdr = llm_rt_header(lit);
    CHECK(lit_hdr && atomic_load(&lit_hdr->ref_cnt) == LLM_RT_IMMORTAL,
          "immortal literal keeps LLM_RT_IMMORTAL after drop");
}

static void test_managed_pointer_detection(void) {
    char* s = llm_rt_strdup("customer-17");
    CHECK(llm_rt_is_type((long)s, RT_TYPE_STRING), "string recognized");
    CHECK(!llm_rt_is_type((long)s, RT_TYPE_BYTES), "string is not bytes");
    llm_drop((long)s);
}

// --- core-component-abi: type registry ---------------------------------------

static int g_closed = 0;
typedef struct { int fd; } FakeConn;

static void fake_conn_drop(long obj) {
    FakeConn* c = (FakeConn*)obj;
    g_closed++;
    c->fd = -1;
}

static void test_type_registry(void) {
    unsigned t = llm_rt_register_type("test.fake_conn", fake_conn_drop);
    CHECK(t >= RT_TYPE_FIRST_DYNAMIC, "dynamic id %u", t);
    CHECK(llm_rt_register_type("test.fake_conn", fake_conn_drop) == t, "re-registration is stable");
    unsigned t2 = llm_rt_register_type("test.other", NULL);
    CHECK(t2 != t, "distinct names get distinct ids");
    CHECK_STR(llm_rt_type_name(t), "test.fake_conn", "type name lookup");
    CHECK_STR(llm_rt_type_name(RT_TYPE_BYTES), "bytes", "builtin name");

    FakeConn* c = llm_rt_alloc(sizeof(FakeConn), t);
    c->fd = 9;
    llm_dup((long)c); // a second owner (e.g. a pool and a request)
    llm_drop((long)c);
    CHECK(g_closed == 0, "drop with an outstanding reference does not destroy");
    llm_drop((long)c);
    CHECK(g_closed == 1, "last drop calls the component destructor once (calls %d)", g_closed);

    // A type with no destructor is simply freed.
    void* o = llm_rt_alloc(16, t2);
    llm_drop((long)o);
    CHECK(g_closed == 1, "no destructor, no call");
}

// --- core-bytes ---------------------------------------------------------------

static void test_bytes_binary_roundtrip(void) {
    // A DER-encoded ECDSA signature prefix plus embedded NULs: exactly what
    // NUL-terminated strings used to truncate.
    unsigned char raw[] = {0x30, 0x45, 0x02, 0x21, 0x00, 0xff, 0x00, 0x7f, 0x80, 0x00};
    LlmBytes* b = llm_bytes_from(raw, sizeof(raw));
    CHECK(bytes_len((long)b) == 10, "len counts past NUL bytes");
    CHECK(bytes_at((long)b, 4) == 0 && bytes_at((long)b, 5) == 0xff, "byte access");
    CHECK(bytes_at((long)b, 10) == -1 && bytes_at((long)b, -1) == -1, "out of range access is -1");

    long enc = bytes_b64url((long)b);
    CHECK_STR(enc, "MEUCIQD_AH-AAA", "base64url without padding");
    long dec = bytes_from_b64url(enc);
    CHECK(dec && bytes_eq(dec, (long)b), "base64url roundtrip");

    long std = bytes_b64((long)b);
    CHECK_STR(std, "MEUCIQD/AH+AAA==", "standard base64 with padding");
    long dec2 = bytes_from_b64(std);
    CHECK(dec2 && bytes_eq(dec2, (long)b), "standard base64 roundtrip");

    long hex = bytes_hex((long)b);
    CHECK_STR(hex, "3045022100ff007f8000", "hex encoding");
    long back = bytes_from_hex(hex);
    CHECK(back && bytes_eq(back, (long)b), "hex roundtrip");

    CHECK(bytes_to_str((long)b) == 0, "bytes with NUL cannot become a string");
    long ok = bytes_from_str(reg_str("Net 30 terms"));
    long s = bytes_to_str(ok);
    CHECK_STR(s, "Net 30 terms", "text bytes to string");

    // Null (0) and non-string runtime handles are rejected safely.
    CHECK(bytes_len(0) == 0, "null rejected by bytes_len");
    CHECK(bytes_from_b64(0) == 0, "null rejected by bytes_from_b64");
    CHECK(bytes_from_hex(0) == 0, "null rejected by bytes_from_hex");
    CHECK(bytes_eq(0, (long)b) == 0, "null rejected by bytes_eq");
    const unsigned char* vp = NULL;
    size_t vl = 0;
    CHECK(llm_bytes_view(0, &vp, &vl) == 0, "null rejected by llm_bytes_view");
    unsigned non_str_ty = llm_rt_register_type("test.non_bytes_probe", NULL);
    void* non_str = llm_rt_alloc(16, non_str_ty);
    CHECK(bytes_len((long)non_str) == 0, "non-string runtime handle rejected by bytes_len");
    CHECK(llm_bytes_view((long)non_str, &vp, &vl) == 0, "non-string runtime handle rejected by llm_bytes_view");
    llm_drop((long)non_str);

    llm_drop((long)b); llm_drop(enc); llm_drop(dec); llm_drop(std); llm_drop(dec2);
    llm_drop(hex); llm_drop(back); llm_drop(ok); llm_drop(s);
}

static void test_bytes_find(void) {
    // A PDF tail: binary stream bytes (with NULs) before the trailer, and an
    // incremental update, so "startxref" appears twice.
    unsigned char pdf[] = "\x00\xff\x00stream\x00startxref\n100\n%%EOF\n\x00\x01startxref\n2048\n%%EOF\n";
    long b = (long)llm_bytes_from(pdf, sizeof(pdf) - 1);
    long sx = reg_str("startxref");
    long tr = reg_str("trailer");
    CHECK(bytes_find(b, sx) == 10, "find skips past NUL bytes (got %ld)", bytes_find(b, sx));
    CHECK(bytes_rfind(b, sx) == 32, "rfind finds the last trailer (got %ld)", bytes_rfind(b, sx));
    long nul = (long)llm_bytes_from((const unsigned char*)"\x00\x01", 2);
    CHECK(bytes_find(b, nul) == 30, "binary needle (got %ld)", bytes_find(b, nul));
    CHECK(bytes_find(b, tr) == -1 && bytes_rfind(b, tr) == -1, "absent is -1");
    long tiny = bytes_from_str(reg_str("ab"));
    long abc = reg_str("abc");
    long empty = reg_str("");
    long a_s = reg_str("a");
    long b_s = reg_str("b");
    CHECK(bytes_find(tiny, abc) == -1 && bytes_rfind(tiny, abc) == -1, "needle longer than hay");
    CHECK(bytes_find(tiny, empty) == 0 && bytes_rfind(tiny, empty) == 2, "empty needle");
    CHECK(bytes_rfind(tiny, a_s) == 0 && bytes_rfind(tiny, b_s) == 1, "rfind at the edges");
    CHECK(bytes_find(0, a_s) == -1 && bytes_find(b, 0) == -1, "null arguments");
    llm_drop(b); llm_drop(nul); llm_drop(tiny);
}

static long refs(long v) {
    LlmRtHeader* h = llm_rt_header(v);
    return h ? (long)atomic_load(&h->ref_cnt) : -1;
}

// A result set owns the cells its driver allocated, and only those: they
// are released automatically when the refcounted SoA instance drops, or when
// overwritten by S (load-old + store-new + llm_drop(old)); integer columns
// (here 612345 and 99000000000L) are tagged SOA_COL_INT and never dereferenced.
static void test_result_set_cell_ownership(void) {
    long vendor = (long)llm_rt_strdup("Acme Paper");
    long memo = (long)llm_rt_strdup("PO-7731");
    llm_dup(vendor);
    llm_dup(memo); // the test's own references
    DbRows r;
    db_rows_init(&r, 3);
    long row1[3] = {vendor, 612345, memo};
    unsigned char own1[3] = {1, 0, 1};
    db_rows_add(&r, row1, own1);
    long row2[3] = {llm_db_null(), 99000000000L, llm_db_null()};
    unsigned char own2[3] = {1, 0, 1};
    db_rows_add(&r, row2, own2);
    long* inst = (long*)db_rows_finish(&r);
    CHECK(llm_rt_is_type((long)inst, RT_TYPE_SOA), "db_rows_finish returns RT_TYPE_SOA");
    CHECK(inst[0] == 2 && ((long*)inst[2])[0] == 612345, "rows are columnar");
    CHECK(refs(vendor) == 2 && refs(memo) == 2, "finish takes no extra references");

    // Mirror S overwrite on a Str cell: load old, store new, drop old.
    long old_memo = ((long*)inst[3])[0];
    ((long*)inst[3])[0] = reg_str("overwritten by S");
    llm_drop(old_memo);
    CHECK(refs(memo) == 1, "overwriting cell drops old value immediately (%ld)", refs(memo));

    // SoA instance itself is refcounted via llm_dup / llm_drop.
    llm_dup((long)inst);
    llm_drop((long)inst);
    CHECK(refs(vendor) == 2, "dup keeps SoA instance and its cells alive (%ld)", refs(vendor));
    llm_drop((long)inst);
    CHECK(refs(vendor) == 1, "final llm_drop released remaining cells (%ld)", refs(vendor));
    CHECK(llm_db_is_null(llm_db_null()), "the NULL sentinel survives being dropped");

    // abort drops the marked cells and skips the integer ones.
    DbRows a;
    db_rows_init(&a, 2);
    long row3[2] = {vendor, 612345};
    unsigned char own3[2] = {1, 0};
    llm_dup(vendor);
    db_rows_add(&a, row3, own3);
    db_rows_abort(&a);
    CHECK(refs(vendor) == 1, "abort released the text cell only");

    // Schema-driven drop on llm_soa_alloc: skips SOA_COL_INT, drops SOA_COL_STR.
    unsigned char col_types[2] = {SOA_COL_INT, SOA_COL_STR};
    long* plain = llm_soa_alloc(1, 2, col_types);
    CHECK(plain != NULL && llm_rt_is_type((long)plain, RT_TYPE_SOA), "llm_soa_alloc has RT_TYPE_SOA");
    ((long*)plain[1])[0] = 612345;
    ((long*)plain[2])[0] = llm_dup(vendor);
    CHECK(refs(vendor) == 2, "dup before storing into col 1");
    llm_drop((long)plain);
    CHECK(refs(vendor) == 1, "llm_drop(SoA) drops SOA_COL_STR and skips SOA_COL_INT");
    llm_drop(vendor);
    llm_drop(memo);
}

static void test_bytes_strict_decoding(void) {
    // RFC 4648 test vectors.
    const char* plain[] = {"", "f", "fo", "foo", "foob", "fooba", "foobar"};
    const char* b64[] = {"", "Zg==", "Zm8=", "Zm9v", "Zm9vYg==", "Zm9vYmE=", "Zm9vYmFy"};
    for (int i = 0; i < 7; i++) {
        long b = bytes_from_str(reg_str(plain[i]));
        long e = bytes_b64(b);
        CHECK_STR(e, b64[i], "RFC 4648 vector");
        llm_drop(b);
        llm_drop(e);
    }
    // Negative cases: a JWT segment must not decode leniently.
    CHECK(bytes_from_b64url(reg_str("ab$c")) == 0, "invalid character rejected");
    CHECK(bytes_from_b64url(reg_str("abcde")) == 0, "impossible length rejected");
    CHECK(bytes_from_b64url(reg_str("Zh")) == 0, "non-canonical trailing bits rejected");
    CHECK(bytes_from_b64url(reg_str("Zm9v+A")) == 0, "standard alphabet rejected by url decoder");
    CHECK(bytes_from_b64(reg_str("Zm9v-A")) == 0, "url alphabet rejected by standard decoder");
    CHECK(bytes_from_hex(reg_str("abc")) == 0, "odd hex length rejected");
    CHECK(bytes_from_hex(reg_str("zz")) == 0, "invalid hex rejected");
}

static void test_bytes_slicing_and_concat(void) {
    long invoice = bytes_from_str(reg_str("INV-2026-000123|USD|1999.00"));
    long id = bytes_slice(invoice, 0, 15);
    long id_s = bytes_to_str(id);
    CHECK_STR(id_s, "INV-2026-000123", "slice");
    CHECK(bytes_slice(invoice, 20, 100) == 0, "slice past end rejected");
    CHECK(bytes_slice(invoice, -1, 2) == 0, "negative offset rejected");
    CHECK(bytes_slice(invoice, 27, 0) != 0, "empty slice at end allowed");
    long both = bytes_concat(id, reg_str("-PAID"));
    long both_s = bytes_to_str(both);
    CHECK_STR(both_s, "INV-2026-000123-PAID", "concat bytes with string");
    CHECK(bytes_eq(id, reg_str("INV-2026-000123")), "eq against string");
    CHECK(!bytes_eq(id, reg_str("INV-2026-000124")), "eq detects difference");
    CHECK(!bytes_eq(id, reg_str("INV-2026-00012")), "eq detects length difference");
    llm_drop(invoice); llm_drop(id); llm_drop(id_s); llm_drop(both); llm_drop(both_s);
}

static void test_bytes_files(void) {
    unsigned char png_header[] = {0x89, 'P', 'N', 'G', '\r', '\n', 0x1a, '\n', 0, 0, 0, 0x0d};
    LlmBytes* b = llm_bytes_from(png_header, sizeof(png_header));
    const char* path = "/tmp/llm_bytes_receipt.png";
    long path_v = reg_str(path);
    CHECK(bytes_write_file(path_v, (long)b) == 12, "write binary file");
    long r = bytes_read_file(path_v, 0);
    CHECK(r && bytes_eq(r, (long)b), "read back identical bytes");
    CHECK(bytes_read_file(path_v, 4) == 0, "file larger than max_len refused");
    CHECK(bytes_read_file(reg_str("/tmp/does-not-exist-llm"), 0) == 0, "missing file returns 0");
    CHECK(bytes_read_file(reg_str("/tmp"), 0) == 0, "directory refused");
    unlink(path);
    llm_drop((long)b);
    llm_drop(r);
}

int main(void) {
    RUN(test_io_handles_and_file_write);
    RUN(test_managed_pointer_detection);
    RUN(test_type_registry);
    RUN(test_bytes_binary_roundtrip);
    RUN(test_bytes_find);
    RUN(test_result_set_cell_ownership);
    RUN(test_bytes_strict_decoding);
    RUN(test_bytes_slicing_and_concat);
    RUN(test_bytes_files);
    TEST_EXIT();
}
