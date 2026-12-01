//go:build darwin && arm64

package kasane

// #cgo LDFLAGS: ${SRCDIR}/lib/darwin_arm64/libkasane_ffi.a -liconv -lSystem -lc -lm
import "C"
