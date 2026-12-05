; inherits: toml

; Every `when` value is a CEL expression (romnn/hellnah#106), without the string's quotes:
; three of them for a multi-line string, one for any other.

((pair
  (bare_key) @_key
  (string) @injection.content)
  (#eq? @_key "when")
  (#match? @injection.content "^(\"\"\"|''')")
  (#set! injection.language "cel")
  (#offset! @injection.content 0 3 0 -3))

((pair
  (bare_key) @_key
  (string) @injection.content)
  (#eq? @_key "when")
  (#not-match? @injection.content "^(\"\"\"|''')")
  (#set! injection.language "cel")
  (#offset! @injection.content 0 1 0 -1))
