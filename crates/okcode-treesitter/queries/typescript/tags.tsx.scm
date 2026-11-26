; TSX only (appended when the tsx grammar is compiled): a capitalised JSX element renders a
; component, which the caller index counts as a call of it (`<TopCities />` calls TopCities).
(jsx_opening_element
  name: (identifier) @name
  (#match? @name "^[A-Z]")) @reference.call
(jsx_self_closing_element
  name: (identifier) @name
  (#match? @name "^[A-Z]")) @reference.call
