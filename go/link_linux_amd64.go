//go:build linux && amd64

package kasane

// #cgo LDFLAGS: ${SRCDIR}/lib/linux_amd64/libkasane_ffi.a -lgcc_s -lutil -lrt -lpthread -lm -ldl -lc
import "C"
