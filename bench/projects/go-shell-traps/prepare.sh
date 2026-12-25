# The modules of go.sum, each checked by go against its hash there.
GOPROXY=https://proxy.golang.org go mod download
# Built once, so that a run does not begin with it.
go test -count=1 -run NONE -short ./... > /dev/null
