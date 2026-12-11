PREFIX ?= /usr/local
BUILD_DIR ?= ../../../target/rose
PKG_CONFIG ?= pkg-config

builder := $(BUILD_DIR)/rose-builder
rapdir := $(DESTDIR)$(PREFIX)/lib/calvados/rap
files := daemon_signer.py session_signer.py capture_request.py package.py apple_tss.py apple-root.pem
libs := libtatsu-1.0 libplist-2.0

.PHONY: all install
all: $(builder)

$(builder): check_rose_builder.c
	mkdir -p "$(BUILD_DIR)"
	$(CC) -std=c17 $(CPPFLAGS) $(CFLAGS) $$($(PKG_CONFIG) --cflags $(libs)) \
		"$<" -o "$@" $(LDFLAGS) $$($(PKG_CONFIG) --libs $(libs))

install: $(builder)
	install -d "$(rapdir)"
	install -m 755 "$(builder)" "$(rapdir)/rose-builder"
	install -m 644 $(files) "$(rapdir)/"
