TARGET?=vcd
all: $(TARGET)
install: $(TARGET); install -v -D $< $(DESTDIR)/usr/bin/$<
clean: ; $(RM) $(TARGET)
test: $(TARGET)
	@ret=0; for f in $(notdir $(wildcard samples/*.vcd)); do \
		if ./$< < samples/$$f | cmp - tests/$$f.yml; \
		then echo "PASS $$f"; else echo "FAIL $$f"; ret=1; fi; \
	done; exit $$ret
.PHONY: all install clean test
