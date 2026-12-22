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
]
