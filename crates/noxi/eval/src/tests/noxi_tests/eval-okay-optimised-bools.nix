let
  makeTrue = _: true;
  makeFalse = _: false;
in
[
  # useless `false`
  (false || makeTrue null) # true
  (makeTrue null || false) # true

  # useless `true`
  (true && makeFalse null) # false
  (makeFalse null && true) # false

  # useless `||`
  (true || makeFalse null) # true
  (makeFalse null || true) # true

  # useless `&&`
  (false && makeTrue null) # false
  (makeTrue null && false) # false

  # jumps in the dropped operand
  (true || (makeTrue null || makeFalse null)) # true
  (false && !(makeTrue null || makeFalse null)) # false
  (makeTrue null && makeTrue null && (true || (makeTrue null && makeFalse null))) # true

  # closures with captures in the dropped operand
  (let t = 1; in true || (y: t == y) 1) # true
  ((x: true || (y: x == y) 1) 2) # true
  (let t = x: true; f = x: false; in true || ({ a ? (t 1 || f 1) }: a || f 1) { }) # true

  # bindings defined after the dropped operand that uses them
  (let a = true || b; b = 2; in a) # true
  (let a = false && (x: x + b) 1; b = 2; in a) # false
  (let a = true || a; in a) # true
  (let f = { x ? (true || y), y ? 2 }: x; in f { }) # true
  (let f = { x ? (false && f { inherit y; }), y ? x }: x; in f { }) # false
  (rec { doCheck = false && stdenv; stdenv = 1; }).doCheck # false
  (rec { inherit (s) c; a = true || c || s; s = { c = 1; }; }).a # true
  (let a.b = true || c; c = a; in a.b) # true
  (let { body = true || late; late = 1; }) # true
  (let a = true || (with late; x); late = { }; in a) # true
  (let g = x: true || g late; late = 1; in g 1) # true

  # two literals
  (true || true)
  (true || false)
  (false || true)
  (false || false)
  (true && true)
  (true && false)
  (false && true)
  (false && false)

  # literals that a surrounding scope redefines
  (let true = 1 == 2; in (x: true || x) (1 == 1)) # true
  (let false = 1 == 1; in map (x: false && x) [ (1 == 1) ]) # [ true ]

  # an operand that does not decide is still evaluated and checked
  (map (x: (builtins.tryEval x).success) [
    (throw "x" || true)
    (throw "x" && false)
    (throw "x" || false)
    (throw "x" && true)
    (false || throw "x")
    (true && throw "x")
  ]) # all false
]
