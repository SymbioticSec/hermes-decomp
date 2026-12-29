function sink() { var s = 0; for (var i = 0; i < arguments.length; i++) s += arguments[i]; return s; }
function many(a) { return sink(a, 1, 2, 3, 4, 5, 6); }
function pick(x) { switch (x) { case 0: return "a"; case 1: return "b"; case 2: return "c"; case 3: return "d"; case 4: return "e"; case 5: return "f"; case 6: return "g"; case 7: return "h"; case 8: return "i"; case 9: return "j"; case 10: return "k"; default: return "z"; } }
function word(x) { switch (x) { case "aa": return 1; case "bb": return 2; case "cc": return 3; case "dd": return 4; case "ee": return 5; case "ff": return 6; case "gg": return 7; case "hh": return 8; case "ii": return 9; case "jj": return 10; default: return 0; } }
function guard(x) { try { if (x) throw x; return 1; } catch (e) { return e + "é"; } }
function dupA(a) { return a + 1; }
function dupB(a) { return a + 1; }
print(many(1), pick(3), pick(99), word("ee"), guard(4), guard(0), dupA(1), dupB(2));
