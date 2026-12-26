#include <ctype.h>
#include <inttypes.h>  // for scanf(u64) portability
#include <stdint.h>    // u64 typedef
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "khash.h"

#define USAGE "USAGE: vcd < in.vcd > out.ascii :\n"
#define PROLOG "Fatal error. Send the VCD on https://github.com/yne/vcd/issues"
#define die(...) exit(fprintf(stderr, PROLOG "\nReason: " __VA_ARGS__))

#define SFL 127                     // scanf Token limit
#define ITV_TIME 10                 // sample interval to display timestamp
#define VALUES "0123456789zZxXbU-"  // allowed bus values/types
#define MAX(A, B) (A > B ? A : B)
#define VAL(A) #A
#define TXT(A) VAL(A)

typedef char Token[SFL + 1];  // parsing token (channel name, scope name, ...)
typedef struct {
  char *low, *raise, *high, *drown, *start, *end;
  unsigned skip;
} PrintOpt;
typedef struct {
  // could have as much state as it bus size but nobody handle such case
  // 'UZX' => show state
  // '\0' => show .val
  char state;
  unsigned val;
} Sample;
typedef struct Scope {
  struct Scope* parent;  // NULL = default scope
  unsigned group;        // print order (same path => same group)
  char path[];           // parent.child
} Scope;
typedef struct {
  khint64_t id;
  unsigned size;
  Scope* scope;
  Token name;
  Sample* samples;
} Channel;

KHASH_MAP_INIT_INT64(chan, Channel)  // channel ID (see chanId) => Channel
KHASH_MAP_INIT_STR(scope, unsigned)  // scope path => group
typedef khash_t(chan) ChanMap;
typedef khash_t(scope) ScopeMap;

typedef struct {
  ChanMap* ch;
  ScopeMap* scopes;
  unsigned total, chan_str;
  float scale;                // duration of each sample
  Token date, version, unit;  // file info
  // parsing related values
  Scope* scope_cur;
  unsigned scope_lim, ch_lim, sz_lim;
} ParseCtx;

/* convert a base-94 or 'c'+num chan id (!...~) to integer */
khint64_t chanId(char* str_id, unsigned isStr) {
  if (isStr) return strtoull(str_id + 1, NULL, 10);
  khint64_t id = 0;
  if (strlen(str_id) > 9) die("channel ID too long: %s\n", str_id);  // > 64bit
  for (size_t i = strlen(str_id); i >= 1; i--) {
    id = (id * 94) + str_id[i - 1] - '!' + 1;  // +1: '!' differs from '!!'
  }
  return id;
}

/* add (or replace) a channel */
void addChannel(ParseCtx* p, khint64_t id, Channel c) {
  int ret;
  khiter_t k = kh_put(chan, p->ch, id, &ret);
  if (ret < 0) die("can't allocate channel\n");
  c.id = id;
  kh_value(p->ch, k) = c;
}

/* enter a scope nested in the current one */
void enterScope(ParseCtx* p, char* name) {
  int ret;
  // the default scope isn't part of the path
  Scope* parent = p->scope_cur;
  char* prefix = parent && parent->parent ? parent->path : "";
  size_t len = strlen(prefix) + strlen(name) + 2;  // '.' and '\0'
  Scope* scope = malloc(sizeof(*scope) + len);
  scope->parent = parent;
  snprintf(scope->path, len, "%s%s%s", prefix, *prefix ? "." : "", name);
  khiter_t k = kh_put(scope, p->scopes, scope->path, &ret);
  if (ret < 0) die("can't allocate scope\n");
  if (ret) kh_value(p->scopes, k) = kh_size(p->scopes);  // new path
  scope->group = kh_value(p->scopes, k);
  p->scope_cur = scope;
}

/* order channels by scope, then by ID */
int cmpChannel(const void* a, const void* b) {
  const Channel *x = *(Channel**)a, *y = *(Channel**)b;
  unsigned gx = x->scope->group, gy = y->scope->group;
  if (gx != gy) return gx < gy ? -1 : 1;
  return (x->id > y->id) - (x->id < y->id);
}

/* list every channel grouped by scope (khash iteration is unordered) */
Channel** sortedChannels(ChanMap* ch) {
  Channel** list = malloc(sizeof(*list) * (kh_size(ch) + 1));
  size_t n = 0;
  for (khiter_t k = kh_begin(ch); k != kh_end(ch); k++) {
    if (kh_exist(ch, k)) list[n++] = &kh_value(ch, k);
  }
  qsort(list, n, sizeof(*list), cmpChannel);
  return list;
}

size_t unilen(char* s) {
  size_t j = 0;
  for (; *s; s++) j += ((*s & 0xc0) != 0x80);
  return j;
}

/* read a $instruction and it opt if needed until $end*/
void parseVcdInstruction(ParseCtx* p) {
  Token token;
  scanf("%" TXT(SFL) "s", token);
  if (!strcmp("var", token)) {
    Token id;
    Channel c = {.scope = p->scope_cur, .samples = calloc(1, sizeof(Sample))};
    scanf(" %*s %u %" TXT(SFL) "[^ ] %" TXT(SFL) "[^$]", &c.size, id, c.name);
    p->ch_lim = MAX(p->ch_lim, strlen(c.name));
    p->sz_lim = MAX(p->sz_lim, c.size);
    addChannel(p, chanId(id, p->chan_str), c);
  } else if (!strcmp("scope", token)) {
    Token name = "";
    scanf("%*s %" TXT(SFL) "[^ $]", name);
    enterScope(p, name);
    p->scope_lim = MAX(p->scope_lim, strlen(name));
  } else if (!strcmp("date", token)) {
    scanf("\n%" TXT(SFL) "[^$\n]", p->date);
  } else if (!strcmp("version", token)) {
    scanf("\n%" TXT(SFL) "[^$\n]", p->version);
    // ROHD use 's'+digit channel ID sequencing
    p->chan_str = strstr(p->version, "ROHD") != NULL;
  } else if (!strcmp("timescale", token)) {
    scanf("\n%f%" TXT(SFL) "[^$\n]", &p->scale, p->unit);
  } else if (!strcmp("comment", token)) {
    scanf("\n%*[^$]");
  } else if (!strcmp("upscope", token)) {
    scanf("\n%*[^$]");
    if (p->scope_cur->parent) p->scope_cur = p->scope_cur->parent;
  } else if (!strcmp("enddefinitions", token)) {
    scanf("\n%*[^$]");
  } else if (!strcmp("dumpvars", token)) {
  } else if (!strcmp("end", token)) {
  } else {
    printf("unknown token : %s\n", token);
  }
}
/* Parse a time line (ex: '#210000000') and copy all previous samples values */
void parseVcdTimestamp(ParseCtx* p) {
  // copy previous sample on every channel
  if (p->total > 0) {
    for (khiter_t k = kh_begin(p->ch); k != kh_end(p->ch); k++) {
      if (!kh_exist(p->ch, k)) continue;  // skip unused buckets
      Channel* ch = &kh_value(p->ch, k);
      ch->samples = realloc(ch->samples, sizeof(Sample) * (p->total + 1));
      ch->samples[p->total] = ch->samples[p->total - 1];
    }
  }
  uint64_t _unused;
  scanf("%" PRIu64, &_unused);  // p->timestamps[p->total]
  p->total++;
}
/*
sample line end with the channel ID and start either with a state or data:
1^
Z^
b0100 ^
0! 0" 1# 0$ 1% 0& 1'
*/
void parseVcdSample(ParseCtx* p, int c) {
  Sample s = {'\0', 0};
  if (c == 'b') {
    for (c = getchar(); c != EOF && c != ' '; c = getchar()) {
      if (c == '0' || c == '1') {
        s.val = s.val * 2 + (c - '0');
      } else if (strchr(VALUES, c)) {
        s.state = c;
      } else {
        die("Unknown sample value: %c", c);
      }
    }
  } else {
    s.state = isalpha(c) ? c : '\0';
    s.val = isdigit(c) ? c - '0' : 0;
  }
  Token id_str;
  scanf("%" TXT(SFL) "[^ \n]", id_str);
  if (!p->total) return;  // ROHD define value BEFORE timestamp #0
  khiter_t k = kh_get(chan, p->ch, chanId(id_str, p->chan_str));
  if (k == kh_end(p->ch)) die("undeclared channel: %s\n", id_str);
  kh_value(p->ch, k).samples[p->total - 1] = s;
}

void parseVcd(ParseCtx* p) {
  for (int c = getchar(); c != EOF; c = getchar()) {
    if (isspace(c)) continue;
    if (c == '$') {
      parseVcdInstruction(p);
    } else if (c == '#') {
      parseVcdTimestamp(p);
    } else if (strchr(VALUES, c)) {
      parseVcdSample(p, c);
    } else {
      die("unknow char : %c\n", c);
    }
  }
}

void printYml(ParseCtx* p, PrintOpt* opt) {
  if (unilen(opt->high) != 1) die("high waveform length must be 1");
  if (unilen(opt->low) != 1) die("low waveform length must be 1");
  if (unilen(opt->drown) > 1) die("drown waveform length must be 1 or empty");
  if (unilen(opt->raise) > 1) die("raise waveform length must be 1 or empty");

  int zoom = (p->sz_lim + 7) >> 2;  // how many char per sample (8bit => 2)
  int trans = *opt->drown && *opt->raise;
  printf("global:\n");
  printf("  zoom: %i\n", zoom);
  printf("  date: %s\n", p->date);
  printf("  total: %i\n", p->total);
  printf("  skip: %i\n", opt->skip);
  printf("  time:\n");
  printf("    scale: %.2f\n", p->scale);
  printf("    unit: %s\n", p->unit ?: "?");
  printf("    %-*s: %s", p->ch_lim, "line", opt->start);
  for (double smpl = opt->skip; smpl < p->total; smpl += ITV_TIME) {
    printf("%-*g ", ITV_TIME * zoom - 1, smpl * p->scale);
  }
  printf("%s\nchannels:\n", opt->end);
  Channel** list = sortedChannels(p->ch);
  Channel* last = NULL;  // last printed channel
  for (size_t i = 0; i < kh_size(p->ch); i++) {
    Channel* ch = list[i];
    // skip empty ch
    if (!ch->size) continue;
    // print scope (if changed)
    if (!last || ch->scope->group != last->scope->group) {
      printf("  %s:\n", ch->scope->path);
    }
    last = ch;

    printf("    %-*s: %s", p->ch_lim, ch->name, opt->start);
    for (Sample* s = ch->samples + opt->skip; s < ch->samples + p->total; s++) {
      Sample* prev = s > ch->samples ? s - 1 : s;
      if (s->state) {  // state data: UUUUZZZZ-
        printf("%-*c", zoom, s->state);
      } else if (ch->size == 1) {  // binary wave: ▁▁/▔▔
        // have a different data => print a transition
        for (int w = 0; w < zoom; w++) {
          if (!w && trans && s->state == prev->state && s->val != prev->val)
            printf("%s", prev->val ? opt->drown : opt->raise);
          else
            printf("%s", s->val ? opt->high : opt->low);
        }
      } else {  // bus : show hex value
        printf("%-*X", zoom, s->val);
      }
    }
    printf("%s\n", opt->end);
  }
  free(list);
}

int main() {
  PrintOpt opt = {getenv("LOW") ?: "▁",       getenv("RAISE") ?: "╱",
                  getenv("HIGH") ?: "▔",      getenv("DROWN") ?: "╲",
                  getenv("STX") ?: "\"",      getenv("ETX") ?: "\"",
                  atoi(getenv("SKIP") ?: "0")};
  // PrintOpt opt = {"_", "/", "#", "\\"} {"▁", "╱", "▔", "╲"};
  ParseCtx ctx = {.ch = kh_init(chan), .scopes = kh_init(scope)};
  enterScope(&ctx, "default");
  parseVcd(&ctx);
  printYml(&ctx, &opt);
  return 0;
}
