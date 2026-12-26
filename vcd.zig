//! vcd: VCD (stdin) -> ASCII waveform YAML (stdout). Zig port of vcd.c, std only.
//! Written for Zig 0.16.x.  Build: zig build-exe vcd.zig -O ReleaseFast
//! Usage: vcd < in.vcd > out.ascii
//! Env: LOW RAISE HIGH DROWN STX ETX SKIP (same as the C version)

const std = @import("std");
const File = std.Io.File;

const gpa = std.heap.smp_allocator;
var io: std.Io = undefined; // set by main

// std.Io crashes on asynchronous pipes (the ones from Git Bash) once they are full.
// ReadFile and WriteFile wait for the completion instead.
const is_windows = @import("builtin").os.tag == .windows;
const win = struct {
    const HANDLE = std.os.windows.HANDLE;
    extern "kernel32" fn ReadFile(HANDLE, [*]u8, u32, *u32, ?*anyopaque) callconv(.winapi) c_int;
    extern "kernel32" fn WriteFile(HANDLE, [*]const u8, u32, *u32, ?*anyopaque) callconv(.winapi) c_int;
};

fn writeAll(file: File, bytes: []const u8) !void {
    if (!is_windows) return file.writeStreamingAll(io, bytes);
    var off: usize = 0;
    while (off < bytes.len) {
        var n: u32 = 0;
        if (win.WriteFile(file.handle, bytes[off..].ptr, @intCast(bytes.len - off), &n, null) == 0) {
            return switch (std.os.windows.GetLastError()) {
                .BROKEN_PIPE, .NO_DATA => error.BrokenPipe,
                else => error.Unexpected,
            };
        }
        off += n;
    }
}

/// return 0 at the end of the stream (or on error)
fn readSome(file: File, buf: []u8) usize {
    if (is_windows) {
        var n: u32 = 0;
        return if (win.ReadFile(file.handle, buf.ptr, @intCast(buf.len), &n, null) != 0) n else 0;
    }
    while (true) { // reading 0 byte isn't the end of the stream
        const n = file.readStreaming(io, &.{buf}) catch return 0;
        if (n > 0) return n;
    }
}

const SFL = 127; // scanf token limit
const ITV_TIME = 10; // sample interval to display timestamp
const VALUES = "0123456789zZxXbU-"; // allowed bus values/types

// ---------- stdout buffer + fatal errors ----------

var out_buf: [1 << 16]u8 = undefined;
var out_len: usize = 0;

fn flushOut() void {
    writeAll(File.stdout(), out_buf[0..out_len]) catch |e| switch (e) {
        error.BrokenPipe => std.process.exit(0),
        else => std.process.exit(1),
    };
    out_len = 0;
}

fn put(bytes: []const u8) void {
    var rest = bytes;
    while (rest.len > 0) {
        if (out_len == out_buf.len) flushOut();
        const n = @min(rest.len, out_buf.len - out_len);
        @memcpy(out_buf[out_len..][0..n], rest[0..n]);
        out_len += n;
        rest = rest[n..];
    }
}

fn putFmt(comptime fmt: []const u8, args: anytype) void {
    var tmp: [256]u8 = undefined;
    const s = std.fmt.bufPrint(&tmp, fmt, args) catch @panic("format buffer too small");
    put(s);
}

fn die(comptime fmt: []const u8, args: anytype) noreturn {
    var tmp: [512]u8 = undefined;
    const s = std.fmt.bufPrint(
        &tmp,
        "Fatal error. Send the VCD on https://github.com/yne/vcd/issues\nReason: " ++ fmt ++ "\n",
        args,
    ) catch "Fatal error.\n";
    writeAll(File.stderr(), s) catch {};
    flushOut();
    std.process.exit(1);
}

fn oom() noreturn {
    die("out of memory", .{});
}

// ---------- small helpers ----------

// C isspace() in the "C" locale
fn isSpace(b: u8) bool {
    return b == ' ' or (b >= 9 and b <= 13);
}
fn isDigit(b: u8) bool {
    return b >= '0' and b <= '9';
}
fn isAlpha(b: u8) bool {
    return (b | 0x20) >= 'a' and (b | 0x20) <= 'z';
}

// scanf scan-set predicates
fn notSpace(b: u8) bool {
    return !isSpace(b);
}
fn notBlank(b: u8) bool { // [^ ]
    return b != ' ';
}
fn notDollar(b: u8) bool { // [^$]
    return b != '$';
}
fn notDollarNl(b: u8) bool { // [^$\n]
    return b != '$' and b != '\n';
}
fn notBlankDollar(b: u8) bool { // [^ $]
    return b != ' ' and b != '$';
}
fn notBlankNl(b: u8) bool { // [^ \n]
    return b != ' ' and b != '\n';
}

fn atoi(s: []const u8) i64 {
    var i: usize = 0;
    while (i < s.len and isSpace(s[i])) i += 1;
    var neg = false;
    if (i < s.len and (s[i] == '+' or s[i] == '-')) {
        neg = s[i] == '-';
        i += 1;
    }
    var n: i64 = 0;
    while (i < s.len and isDigit(s[i])) : (i += 1) {
        n = n *| 10 +| @as(i64, s[i] - '0');
    }
    return if (neg) -n else n;
}

/// number of UTF-8 code points
fn unilen(s: []const u8) usize {
    var n: usize = 0;
    for (s) |b| {
        if ((b & 0xC0) != 0x80) n += 1;
    }
    return n;
}

/// convert a base-94 (!...~) or 's'+num (ROHD) channel id to integer
fn chanId(id: []const u8, is_str: bool) u64 {
    if (is_str) return @bitCast(atoi(id[1..]));
    if (id.len > 9) die("channel ID too long: {s}", .{id}); // > 64bit
    var acc: u64 = 0;
    var i = id.len;
    while (i > 0) : (i -= 1) { // last char is the most significant digit
        const sb: i8 = @bitCast(id[i - 1]);
        const d: i64 = @as(i64, sb) - 33 + 1; // +1: '!' differs from '!!'
        acc = acc *% 94 +% @as(u64, @bitCast(d));
    }
    return acc;
}

// ---------- buffered stdin with scanf-like helpers ----------

const Input = struct {
    buf: [1 << 16]u8 = undefined,
    pos: usize = 0,
    len: usize = 0,

    fn peek(self: *Input) ?u8 {
        if (self.pos == self.len) {
            self.pos = 0;
            self.len = readSome(File.stdin(), &self.buf);
        }
        if (self.pos < self.len) return self.buf[self.pos];
        return null;
    }
    fn bump(self: *Input) ?u8 {
        const b = self.peek() orelse return null;
        self.pos += 1;
        return b;
    }
    fn skipWs(self: *Input) void {
        self.skipWhile(isSpace);
    }
    fn skipWhile(self: *Input, comptime pred: fn (u8) bool) void {
        while (self.peek()) |b| {
            if (!pred(b)) break;
            self.pos += 1;
        }
    }
    /// scanf("%<dst.len>[...]"): take up to dst.len bytes matching pred (no leading-ws skip)
    fn takeWhile(self: *Input, dst: []u8, comptime pred: fn (u8) bool) []u8 {
        var n: usize = 0;
        while (n < dst.len) {
            const b = self.peek() orelse break;
            if (!pred(b)) break;
            dst[n] = b;
            n += 1;
            self.pos += 1;
        }
        return dst[0..n];
    }
    /// scanf("%u")
    fn scanU32(self: *Input) ?u32 {
        self.skipWs();
        var neg = false;
        if (self.peek()) |b| {
            if (b == '-' or b == '+') {
                neg = b == '-';
                self.pos += 1;
            }
        }
        var n: u64 = 0;
        var any = false;
        while (self.peek()) |b| {
            if (!isDigit(b)) break;
            n = n *| 10 +| @as(u64, b - '0');
            self.pos += 1;
            any = true;
        }
        if (!any) return null;
        if (neg) n = 0 -% n;
        return @truncate(n);
    }
    /// scanf("%f") (decimal forms only)
    fn scanF32(self: *Input) ?f32 {
        self.skipWs();
        var buf: [96]u8 = undefined;
        var n: usize = 0;
        if (self.peek()) |b| {
            if (b == '-' or b == '+') {
                if (b == '-') {
                    buf[n] = '-';
                    n += 1;
                }
                self.pos += 1;
            }
        }
        var digits: usize = 0;
        while (self.peek()) |b| {
            if (!isDigit(b)) break;
            if (n < 80) {
                buf[n] = b;
                n += 1;
            }
            self.pos += 1;
            digits += 1;
        }
        if (self.peek() == '.') {
            self.pos += 1;
            if (digits == 0) {
                buf[n] = '0';
                n += 1;
            }
            var started = false;
            while (self.peek()) |b| {
                if (!isDigit(b)) break;
                if (!started) {
                    buf[n] = '.';
                    n += 1;
                    started = true;
                }
                if (n < 80) {
                    buf[n] = b;
                    n += 1;
                }
                self.pos += 1;
                digits += 1;
            }
        }
        if (digits == 0) return null;
        if (self.peek()) |b| {
            if (b == 'e' or b == 'E') {
                self.pos += 1;
                var eb: [16]u8 = undefined;
                var en: usize = 0;
                if (self.peek()) |sg| {
                    if (sg == '-' or sg == '+') {
                        eb[en] = sg;
                        en += 1;
                        self.pos += 1;
                    }
                }
                var ed: usize = 0;
                while (self.peek()) |d| {
                    if (!isDigit(d)) break;
                    if (en < eb.len) {
                        eb[en] = d;
                        en += 1;
                    }
                    self.pos += 1;
                    ed += 1;
                }
                if (ed > 0 and en < eb.len) {
                    buf[n] = 'e';
                    n += 1;
                    @memcpy(buf[n..][0..en], eb[0..en]);
                    n += en;
                }
            }
        }
        return std.fmt.parseFloat(f32, buf[0..n]) catch null;
    }
};

var inp: Input = .{};

// ---------- data model ----------

const Sample = struct {
    // 'UZX-...' => show state ; 0 => show val
    state: u8 = 0,
    val: u32 = 0,
};

const Samples = std.ArrayListUnmanaged(Sample);

const Scope = struct {
    parent: usize, // position in scopes, the default scope is its own parent
    group: usize, // print order (same path => same group)
    path: []const u8, // parent.child
};

const Channel = struct {
    id: u64,
    size: u32,
    scope: usize, // position in scopes
    name: []const u8, // kept raw, trailing space included (like the C version)
    samples: Samples,
};

fn growTo(list: *Samples, new_len: usize, fill: Sample) void {
    const old = list.items.len;
    list.resize(gpa, new_len) catch oom();
    if (new_len > old) @memset(list.items[old..], fill);
}

fn dupe(s: []const u8) []const u8 {
    return gpa.dupe(u8, s) catch oom();
}

const Vcd = struct {
    channels: std.ArrayListUnmanaged(Channel) = .empty, // dense, only declared channels
    index: std.AutoHashMapUnmanaged(u64, usize) = .empty, // channel id -> position in channels
    scopes: std.ArrayListUnmanaged(Scope) = .empty, // [0] = default
    groups: std.StringHashMapUnmanaged(usize) = .empty, // scope path -> group
    scope_cur: usize = 0,
    total: usize = 0,
    chan_str: bool = false,
    scale: f32 = 0,
    date: []const u8 = "",
    version: []const u8 = "",
    unit: []const u8 = "",
    ch_lim: usize = 0,
    sz_lim: u32 = 0,

    /// enter a scope nested in the current one
    fn enterScope(self: *Vcd, name: []const u8) void {
        const parent = self.scope_cur;
        // the default scope isn't part of the path
        const prefix = if (parent != 0) self.scopes.items[parent].path else "";
        const dot = if (prefix.len > 0) "." else "";
        const path = std.mem.concat(gpa, u8, &.{ prefix, dot, name }) catch oom();
        const new_group = self.groups.count();
        const group = self.groups.getOrPutValue(gpa, path, new_group) catch oom();
        self.scope_cur = self.scopes.items.len;
        self.scopes.append(gpa, .{
            .parent = parent,
            .group = group.value_ptr.*,
            .path = path,
        }) catch oom();
    }

    /// read a $instruction and its opts if needed
    fn instruction(self: *Vcd) void {
        var tb: [SFL]u8 = undefined;
        inp.skipWs();
        const token = inp.takeWhile(&tb, notSpace);
        if (std.mem.eql(u8, token, "var")) {
            inp.skipWs();
            inp.skipWhile(notSpace); // var type (wire, reg, ...)
            const size = inp.scanU32() orelse die("malformed $var: missing size", .{});
            inp.skipWs();
            var idb: [SFL]u8 = undefined;
            const id = inp.takeWhile(&idb, notBlank);
            inp.skipWs();
            var nb: [SFL]u8 = undefined;
            const name = inp.takeWhile(&nb, notDollar);
            if (id.len == 0) die("malformed $var: missing channel id", .{});
            self.ch_lim = @max(self.ch_lim, name.len);
            self.sz_lim = @max(self.sz_lim, size);
            const key = chanId(id, self.chan_str);
            var ch = Channel{
                .id = key,
                .size = size,
                .scope = self.scope_cur,
                .name = dupe(name),
                .samples = .empty,
            };
            ch.samples.append(gpa, .{}) catch oom();
            if (self.index.get(key)) |i| {
                self.channels.items[i] = ch;
            } else {
                self.index.put(gpa, key, self.channels.items.len) catch oom();
                self.channels.append(gpa, ch) catch oom();
            }
        } else if (std.mem.eql(u8, token, "scope")) {
            inp.skipWs();
            inp.skipWhile(notSpace); // scope type (module, ...)
            inp.skipWs();
            var nb: [SFL]u8 = undefined;
            self.enterScope(inp.takeWhile(&nb, notBlankDollar));
        } else if (std.mem.eql(u8, token, "date")) {
            inp.skipWs();
            var b: [SFL]u8 = undefined;
            const v = inp.takeWhile(&b, notDollarNl);
            if (v.len > 0) self.date = dupe(v);
        } else if (std.mem.eql(u8, token, "version")) {
            inp.skipWs();
            var b: [SFL]u8 = undefined;
            const v = inp.takeWhile(&b, notDollarNl);
            if (v.len > 0) self.version = dupe(v);
            // ROHD use 's'+digit channel ID sequencing
            self.chan_str = std.mem.indexOf(u8, self.version, "ROHD") != null;
        } else if (std.mem.eql(u8, token, "timescale")) {
            inp.skipWs();
            if (inp.scanF32()) |f| {
                self.scale = f;
                var b: [SFL]u8 = undefined;
                const u = inp.takeWhile(&b, notDollarNl);
                if (u.len > 0) self.unit = dupe(u);
            }
        } else if (std.mem.eql(u8, token, "comment") or std.mem.eql(u8, token, "enddefinitions")) {
            inp.skipWs();
            inp.skipWhile(notDollar);
        } else if (std.mem.eql(u8, token, "upscope")) {
            inp.skipWs();
            inp.skipWhile(notDollar);
            self.scope_cur = self.scopes.items[self.scope_cur].parent;
        } else if (std.mem.eql(u8, token, "dumpvars") or std.mem.eql(u8, token, "end")) {
            // nothing to do
        } else {
            put("unknown token : ");
            put(token);
            put("\n");
        }
    }

    /// Parse a time line (ex: '#210000000') and copy all previous samples values
    fn timestamp(self: *Vcd) void {
        const t = self.total;
        if (t > 0) {
            for (self.channels.items) |*ch| {
                if (ch.size == 0) continue; // skip unused channels
                // reserve first: `last` may be a reference to a buffer that growing would move
                ch.samples.ensureTotalCapacity(gpa, t + 1) catch oom();
                const items = ch.samples.items;
                const last = if (t - 1 < items.len) items[t - 1] else items[items.len - 1];
                growTo(&ch.samples, t + 1, last);
            }
        }
        _ = inp.scanU32(); // the timestamp value itself is not stored
        self.total += 1;
    }

    /// sample line ends with the channel ID and starts either with a state or data:
    /// 1^ | Z^ | b0100 ^ | 0! 0" 1#
    fn sample(self: *Vcd, first: u8) void {
        var s = Sample{};
        if (first == 'b') {
            while (inp.bump()) |c| {
                if (c == ' ') break;
                if (c == '0' or c == '1') {
                    s.val = s.val *% 2 +% @as(u32, c - '0');
                } else if (std.mem.indexOfScalar(u8, VALUES, c) != null) {
                    s.state = c;
                } else {
                    die("Unknown sample value: {c}", .{c});
                }
            }
        } else {
            if (isAlpha(first)) s.state = first;
            if (isDigit(first)) s.val = first - '0';
        }
        var ib: [SFL]u8 = undefined;
        const id = inp.takeWhile(&ib, notBlankNl);
        if (self.total == 0) return; // ROHD define value BEFORE timestamp #0
        if (id.len == 0) die("sample without channel id", .{});
        const i = self.index.get(chanId(id, self.chan_str)) orelse
            die("sample for undeclared channel id: {s}", .{id});
        const ch = &self.channels.items[i];
        const idx = self.total - 1;
        if (idx >= ch.samples.items.len) growTo(&ch.samples, idx + 1, .{});
        ch.samples.items[idx] = s;
    }

    fn parse(self: *Vcd) void {
        while (inp.bump()) |c| {
            if (isSpace(c)) continue;
            if (c == '$') {
                self.instruction();
            } else if (c == '#') {
                self.timestamp();
            } else if (std.mem.indexOfScalar(u8, VALUES, c) != null) {
                self.sample(c);
            } else {
                die("unknow char : {c}", .{c});
            }
        }
    }
};

var vcd: Vcd = .{};

// ---------- output ----------

const PrintOpt = struct {
    low: []const u8,
    raise: []const u8,
    high: []const u8,
    drown: []const u8,
    start: []const u8,
    end: []const u8,
    skip: u32,
};

/// printf("%-*s", width, bytes) (width counted in bytes, like C)
fn left(bytes: []const u8, width: usize) void {
    put(bytes);
    var i = bytes.len;
    while (i < width) : (i += 1) put(" ");
}

fn trimZeros(s: []const u8) []const u8 {
    if (std.mem.indexOfScalar(u8, s, '.') == null) return s;
    return std.mem.trimEnd(u8, std.mem.trimEnd(u8, s, "0"), ".");
}

/// printf("%g", v)
fn fmtG(buf: []u8, v: f64) []const u8 {
    if (std.math.isNan(v)) return "nan";
    if (std.math.isInf(v)) return if (v < 0) "-inf" else "inf";
    var eb: [64]u8 = undefined;
    const e = std.fmt.bufPrint(&eb, "{e:.5}", .{v}) catch unreachable;
    const ei = std.mem.indexOfScalar(u8, e, 'e').?;
    const x = std.fmt.parseInt(i32, e[ei + 1 ..], 10) catch unreachable;
    if (x < -4 or x >= 6) {
        return std.fmt.bufPrint(buf, "{s}e{c}{d:0>2}", .{
            trimZeros(e[0..ei]),
            @as(u8, if (x < 0) '-' else '+'),
            @abs(x),
        }) catch unreachable;
    }
    const prec: usize = @intCast(5 - x);
    inline for (0..6 + 4) |p| {
        if (p == prec) {
            const fmt = comptime std.fmt.comptimePrint("{{d:.{d}}}", .{p});
            const s = std.fmt.bufPrint(buf, fmt, .{v}) catch unreachable;
            return trimZeros(s);
        }
    }
    unreachable;
}

fn sampleAt(ch: *const Channel, i: usize) Sample {
    return if (i < ch.samples.items.len) ch.samples.items[i] else Sample{};
}

fn printYml(v: *const Vcd, opt: *const PrintOpt) void {
    if (unilen(opt.high) != 1) die("high waveform length must be 1", .{});
    if (unilen(opt.low) != 1) die("low waveform length must be 1", .{});
    if (unilen(opt.drown) > 1) die("drown waveform length must be 1 or empty", .{});
    if (unilen(opt.raise) > 1) die("raise waveform length must be 1 or empty", .{});

    const zoom: i32 = @intCast((v.sz_lim +% 7) >> 2); // how many char per sample (8bit => 2)
    const z: usize = @intCast(@max(zoom, 0));
    const trans = opt.drown.len > 0 and opt.raise.len > 0;
    const total = v.total;
    const skip: usize = opt.skip;

    put("global:\n");
    putFmt("  zoom: {d}\n  date: ", .{zoom});
    put(v.date);
    putFmt("\n  total: {d}\n  skip: {d}\n  time:\n    scale: {d:.2}\n    unit: ", .{
        @as(i32, @bitCast(@as(u32, @truncate(total)))),
        @as(i32, @bitCast(opt.skip)),
        @as(f64, v.scale),
    });
    put(v.unit);
    put("\n    ");
    left("line", v.ch_lim);
    put(": ");
    put(opt.start);
    const wi: i32 = ITV_TIME *% zoom -% 1;
    const w: usize = @abs(wi);
    var smpl: f64 = @floatFromInt(opt.skip);
    const totalf: f64 = @floatFromInt(total);
    while (smpl < totalf) : (smpl += ITV_TIME) {
        var gb: [64]u8 = undefined;
        left(fmtG(&gb, smpl * @as(f64, v.scale)), w);
        put(" ");
    }
    put(opt.end);
    put("\nchannels:\n");

    // output is grouped by scope, then ordered by channel id
    var order: std.ArrayListUnmanaged(usize) = .empty;
    for (v.channels.items, 0..) |ch, i| {
        if (ch.size != 0) order.append(gpa, i) catch oom();
    }
    const Ctx = struct {
        v: *const Vcd,
        fn lt(c: @This(), a: usize, b: usize) bool {
            const x = &c.v.channels.items[a];
            const y = &c.v.channels.items[b];
            const gx = c.v.scopes.items[x.scope].group;
            const gy = c.v.scopes.items[y.scope].group;
            return if (gx != gy) gx < gy else x.id < y.id;
        }
    };
    std.mem.sort(usize, order.items, Ctx{ .v = v }, Ctx.lt);

    var last: ?usize = null; // group of the last printed channel
    for (order.items) |ci| {
        const ch = &v.channels.items[ci];
        // print scope (if changed)
        const scope = &v.scopes.items[ch.scope];
        if (last != scope.group) {
            put("  ");
            put(scope.path);
            put(":\n");
        }
        last = scope.group;

        put("    ");
        left(ch.name, v.ch_lim);
        put(": ");
        put(opt.start);
        var i: usize = skip;
        while (i < total) : (i += 1) {
            const s = sampleAt(ch, i);
            const prev = sampleAt(ch, if (i > 0) i - 1 else 0);
            if (s.state != 0) { // state data: UUUUZZZZ-
                left(&[_]u8{s.state}, z);
            } else if (ch.size == 1) { // binary wave: ▁▁╱▔▔
                var k: usize = 0;
                while (k < z) : (k += 1) {
                    if (k == 0 and trans and prev.state == 0 and s.val != prev.val) {
                        put(if (prev.val != 0) opt.drown else opt.raise);
                    } else {
                        put(if (s.val != 0) opt.high else opt.low);
                    }
                }
            } else { // bus: show hex value
                var hb: [16]u8 = undefined;
                const hs = std.fmt.bufPrint(&hb, "{X}", .{s.val}) catch unreachable;
                left(hs, z);
            }
        }
        put(opt.end);
        put("\n");
    }
}

pub fn main(init: std.process.Init) void {
    io = init.io;
    const env = init.environ_map;
    const opt = PrintOpt{
        .low = env.get("LOW") orelse "▁",
        .raise = env.get("RAISE") orelse "╱",
        .high = env.get("HIGH") orelse "▔",
        .drown = env.get("DROWN") orelse "╲",
        .start = env.get("STX") orelse "\"",
        .end = env.get("ETX") orelse "\"",
        .skip = @truncate(@as(u64, @bitCast(atoi(env.get("SKIP") orelse "0")))),
    };

    vcd.enterScope("default");
    vcd.parse();
    printYml(&vcd, &opt);
    flushOut();
}
