//go:build !(linux && arm64) && !(linux && amd64) && !(darwin && arm64)

package kasane

// No prebuilt kasane library is committed for this GOOS/GOARCH. The
// supported ones are linux/arm64, linux/amd64 and darwin/arm64.
var _ = kasaneHasNoPrebuiltLibraryForThisPlatform
