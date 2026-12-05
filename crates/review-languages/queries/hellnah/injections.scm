; inherits: toml

; Every `when` value is a CEL expression (romnn/hellnah#106), injected without its quotes:
; three for a multi-line string, one for any other.
; A basic string with an escape stays a string: CEL would read the escape's bytes rather than
; the character it stands for.

((pair
  [(bare_key) (quoted_key)] @_key
  (string) @injection.content)
  (#any-of? @_key "when" "\"when\"" "'when'")
  (#match? @injection.content "^'''")
  (#set! injection.language "cel")
  (#offset! @injection.content 0 3 0 -3))

((pair
  [(bare_key) (quoted_key)] @_key
  (string) @injection.content)
  (#any-of? @_key "when" "\"when\"" "'when'")
  (#match? @injection.content "^\"\"\"")
  (#not-match? @injection.content "\\\\")
  (#set! injection.language "cel")
  (#offset! @injection.content 0 3 0 -3))

((pair
  [(bare_key) (quoted_key)] @_key
  (string) @injection.content)
  (#any-of? @_key "when" "\"when\"" "'when'")
  (#match? @injection.content "^'")
  (#not-match? @injection.content "^'''")
  (#set! injection.language "cel")
  (#offset! @injection.content 0 1 0 -1))

((pair
  [(bare_key) (quoted_key)] @_key
  (string) @injection.content)
  (#any-of? @_key "when" "\"when\"" "'when'")
  (#match? @injection.content "^\"")
  (#not-match? @injection.content "^\"\"\"")
  (#not-match? @injection.content "\\\\")
  (#set! injection.language "cel")
  (#offset! @injection.content 0 1 0 -1))
