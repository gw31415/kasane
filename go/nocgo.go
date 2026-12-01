//go:build !cgo

package kasane

// kasane is linked through cgo: build with CGO_ENABLED=1 and a C compiler
// (gcc or clang) on PATH.
var _ = kasaneNeedsCgoEnabledAndACCompiler
