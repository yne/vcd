TARGET?=vcd
all: $(TARGET)
vcd-rs  vcd-rs.exe:  vcd.rs build.rs Cargo.toml Cargo.lock; cargo build --release --locked --target-dir target && cp target/release/$@ $@
vcd-zig vcd-zig.exe: vcd.zig; zig build-exe $< -O ReleaseSmall -mcpu=baseline -femit-bin=$@
install: $(TARGET); install -v -D $< $(DESTDIR)/usr/bin/$<
clean: ; $(RM) $(TARGET)
test: $(TARGET)
	@ret=0; for f in $(notdir $(wildcard samples/*.vcd)); do \
		if ./$< < samples/$$f | cmp - tests/$$f.yml; \
		then echo "PASS $$f"; else echo "FAIL $$f"; ret=1; fi; \
	done; exit $$ret
.PHONY: all install clean test
