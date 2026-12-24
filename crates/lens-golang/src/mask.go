// Command mask answers requests on stdin until it closes. A request is a Go
// file; the reply is the same file with the Go 1.27 syntax tree-sitter-go
// cannot parse overwritten in place. Byte offsets and line breaks never
// move, so the tree built from the reply describes the request.
//
// A request is a little-endian uint32 length and that many bytes. A reply
// is a status byte, then the same framing: 0 and the masked file, or 1 and
// the error go/parser rejected the file with.
//
//   - `new(expr)`: the callee becomes `neW`, an ordinary identifier, so the
//     grammar takes an expression argument. `new(T)` is left alone. The
//     same goes for `make`, which only a shadowing function can be called
//     with an expression first.
//   - `func (r R) M[P any]()`: the type parameter list becomes blanks.
package main

import (
	"bufio"
	"encoding/binary"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"io"
	"os"
)

func main() {
	in := bufio.NewReader(os.Stdin)
	for {
		var size uint32
		if err := binary.Read(in, binary.LittleEndian, &size); err == io.EOF {
			return
		} else if err != nil {
			fail(err)
		}
		source := make([]byte, size)
		if _, err := io.ReadFull(in, source); err != nil {
			fail(err)
		}
		status, body := byte(0), source
		if err := mask(source); err != nil {
			status, body = 1, []byte(err.Error())
		}
		reply := binary.LittleEndian.AppendUint32([]byte{status}, uint32(len(body)))
		if _, err := os.Stdout.Write(append(reply, body...)); err != nil {
			fail(err)
		}
	}
}

func fail(err error) {
	fmt.Fprintln(os.Stderr, err)
	os.Exit(1)
}

// mask overwrites the unsupported syntax in source.
func mask(source []byte) error {
	fset := token.NewFileSet()
	file, err := parser.ParseFile(fset, "", source, parser.SkipObjectResolution)
	if err != nil {
		return err
	}
	// File.Offset ignores //line directives.
	offset := fset.File(file.FileStart).Offset
	ast.Inspect(file, func(node ast.Node) bool {
		switch node := node.(type) {
		case *ast.FuncDecl:
			if node.Recv != nil && node.Type.TypeParams != nil {
				params := node.Type.TypeParams
				blank(source[offset(params.Pos()):offset(params.End())])
			}
		case *ast.CallExpr:
			callee, ok := node.Fun.(*ast.Ident)
			if ok && len(node.Args) > 0 && !isType(node.Args[0]) {
				switch at := source[offset(callee.Pos()):]; callee.Name {
				case "new":
					copy(at, "neW")
				case "make":
					copy(at, "makE")
				}
			}
		}
		return true
	})
	return nil
}

func blank(text []byte) {
	for i, b := range text {
		if b != '\n' && b != '\r' {
			text[i] = ' '
		}
	}
}

// isType reports whether expr has the shape of a type, which is what
// tree-sitter-go accepts as the argument of new. `new(x)` and `new(a.b)`
// count: without type information they could be either.
func isType(expr ast.Expr) bool {
	switch expr := expr.(type) {
	case *ast.Ident, *ast.ArrayType, *ast.ChanType, *ast.FuncType,
		*ast.InterfaceType, *ast.MapType, *ast.StructType:
		return true
	case *ast.ParenExpr:
		return isType(expr.X)
	case *ast.StarExpr:
		return isType(expr.X)
	case *ast.SelectorExpr:
		_, ok := expr.X.(*ast.Ident)
		return ok
	case *ast.IndexExpr:
		return isTypeName(expr.X) && isType(expr.Index)
	case *ast.IndexListExpr:
		return isTypeName(expr.X)
	}
	return false
}

func isTypeName(expr ast.Expr) bool {
	switch expr.(type) {
	case *ast.Ident, *ast.SelectorExpr:
		return isType(expr)
	}
	return false
}
