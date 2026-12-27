namespace Sum
theorem commute (a b : Nat) : a + b = b + a := Nat.add_comm a b
private theorem zero_right (a : Nat) : a + 0 = a := Nat.add_zero a
theorem zero_left (a : Nat) : 0 + a = a := Nat.zero_add a
theorem associate (a b c : Nat) : (a + b) + c = a + (b + c) := Nat.add_assoc a b c
theorem double (a : Nat) : a + a = 2 * a := (Nat.two_mul a).symm
end Sum
