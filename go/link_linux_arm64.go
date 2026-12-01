//go:build linux && arm64

package kasane

// #cgo LDFLAGS: ${SRCDIR}/lib/linux_arm64/libkasane_ffi.a -lgcc_s -lutil -lrt -lpthread -lm -ldl -lc
import "C"
