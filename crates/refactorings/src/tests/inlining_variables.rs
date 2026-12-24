use super::*;

fn inlined(grammar: &str, cases: &[(&str, &str)]) {
    check(Refactoring::InlineVariable, grammar, cases);
}

#[test]
fn in_go() {
    inlined(
        "go",
        &[
            (
                "package a\n\ntype Pair struct{ left, right int }\n\ntype Box struct{ pair Pair }\n\nfunc f(box *Box) {\n\tˇpair := box.pair\n\tbox.pair.left = 5\n\tuse(pair)\n}\n",
                "!`box.pair.left` is assigned on line 9, before `pair` is used on line 10",
            ),
            // Nobody else has a way to a structure that the variable holds itself.
            (
                "package a\n\ntype Pair struct{ left, right int }\n\nfunc f(p Pair) int {\n\tˇleft := p.left\n\tdone()\n\treturn left\n}\n",
                "package a\n\ntype Pair struct{ left, right int }\n\nfunc f(p Pair) int {\n\tdone()\n\treturn ˇp.left\n}\n",
            ),
            (
                "package a\n\ntype Pair struct{ left, right int }\n\nfunc f(p *Pair) int {\n\tˇleft := p.left\n\tdone()\n\treturn left\n}\n",
                "!`done()` is called on line 7, before `left` is used on line 8",
            ),
            (
                "package a\n\ntype Pair struct{ left, right int }\n\nfunc f(p, q *Pair) int {\n\tˇleft := p.left\n\t*q = Pair{}\n\treturn left\n}\n",
                "!`*q` is assigned on line 7, before `left` is used on line 8",
            ),
            (
                "package a\n\nfunc max(a, b int) int {\n\tcount++\n\treturn a\n}\n\nfunc f(a, b int) {\n\tˇx := max(a, b)\n\tuse(x, x)\n}\n",
                "!`max(a, b)` may do something each time it is called, and `x` is used 2 times",
            ),
            // Parentheses only where they are needed.
            (
                "package a\n\nfunc f(a, b, c int) int {\n\tˇsum := a + b\n\tuse(sum, sum-c, c-sum, -sum)\n\treturn sum * c\n}\n",
                "package a\n\nfunc f(a, b, c int) int {\n\tuse(ˇa + b, a + b-c, c-(a + b), -(a + b))\n\treturn (a + b) * c\n}\n",
            ),
            // The comment stays, and so does the name in the string.
            (
                "package a\n\nfunc f(a, b int) {\n\ttotal := a + b // of both\n\tuse(\"total\", totˇal)\n}\n",
                "package a\n\nfunc f(a, b int) {\n\t// of both\n\tuse(\"total\", ˇa + b)\n}\n",
            ),
            (
                "package a\n\nfunc f() error {\n\tif ˇerr := check(); err != nil {\n\t\treturn wrong\n\t}\n\treturn nil\n}\n",
                "package a\n\nfunc f() error {\n\tif ˇcheck() != nil {\n\t\treturn wrong\n\t}\n\treturn nil\n}\n",
            ),
            (
                "package a\n\nfunc f() float64 {\n\tvar ˇhalf float64 = 1\n\treturn half / 2\n}\n",
                "package a\n\nfunc f() float64 {\n\treturn ˇfloat64(1) / 2\n}\n",
            ),
            (
                "package a\n\nfunc f(o Order) {\n\tˇp := Point{1, 2}\n\tif p == o.At {\n\t\tuse(o)\n\t}\n}\n",
                "package a\n\nfunc f(o Order) {\n\tif ˇ(Point{1, 2}) == o.At {\n\t\tuse(o)\n\t}\n}\n",
            ),
        ],
    );
    inlined(
        "go",
        &[
            (
                "package a\n\nfunc f(a int) {\n\tˇx := a + 1\n\tx = 5\n\tuse(x)\n}\n",
                "!`x` is assigned again on line 5",
            ),
            (
                "package a\n\ntype Counter struct{ n int }\n\nfunc (c *Counter) Add() { c.n++ }\n\ntype Shop struct{ counter Counter }\n\nfunc f(s *Shop) {\n\tˇc := s.counter\n\tc.Add()\n\tuse(c)\n}\n",
                "!`c` is changed on line 11, and it is a copy of its value",
            ),
            (
                "package a\n\nfunc f(s *Shop, xs []int) {\n\tˇi := s.at\n\txs[i] = 5\n}\n",
                "package a\n\nfunc f(s *Shop, xs []int) {\n\txs[ˇs.at] = 5\n}\n",
            ),
            // Go may call `Next` before it looks at `count`.
            (
                "package a\n\nfunc f(in *Reader) {\n\tˇcount := in.count\n\tuse(count, in.Next())\n}\n",
                "!`in.Next()` is called on line 5, before `count` is used on line 5",
            ),
            (
                "package a\n\nfunc f(in *Reader) {\n\tˇx := in.Next()\n\tuse(x, x)\n}\n",
                "!`in.Next()` may do something each time it is called, and `x` is used 2 times",
            ),
            (
                "package a\n\nfunc f(a, b int) {\n\tˇx := a + b\n\ta = 1\n\tuse(x)\n}\n",
                "!`a` is assigned on line 5, before `x` is used on line 6",
            ),
            (
                "package a\n\nfunc f(a, b int) {\n\tˇx := a + b\n\tif b > 1 {\n\t\ta := 5\n\t\tuse(x, a)\n\t}\n}\n",
                "!`a` means something else on line 7",
            ),
            (
                "package a\n\nfunc f(in *Reader) {\n\tˇx := in.Next()\n\tfor {\n\t\tuse(x)\n\t}\n}\n",
                "!may be reached many times",
            ),
            (
                "package a\n\nfunc f(in *Reader, ok bool) {\n\tˇx := in.Next()\n\tif ok {\n\t\tuse(x)\n\t}\n}\n",
                "!would no longer be called every time",
            ),
            (
                "package a\n\nfunc f(items []int) {\n\tfor _, item := range items {\n\t\tuse(itˇem)\n\t}\n}\n",
                "!`item` gets a value on every turn of the loop",
            ),
            (
                "package a\n\nfunc f() {\n\tˇa, b := two()\n\tuse(a, b)\n}\n",
                "!`a` is declared together with others",
            ),
        ],
    );
}

#[test]
fn in_java() {
    inlined(
        "java",
        &[
            (
                "class C {\n    int f(int b) {\n        int[] ˇrow = {1, 2};\n        row[0] = b;\n        return row[0];\n    }\n}\n",
                "!`{1, 2}` makes something new each time, and `row` is used 2 times",
            ),
            // There may be another `pick` for an `int`.
            (
                "class C {\n    int f() {\n        long ˇx = 1;\n        return pick(x);\n    }\n}\n",
                "class C {\n    int f() {\n        return pick(ˇ(long) 1);\n    }\n}\n",
            ),
            (
                "class C {\n    long f() {\n        long ˇx = 1;\n        return x;\n    }\n}\n",
                "class C {\n    long f() {\n        return ˇ1;\n    }\n}\n",
            ),
            (
                "class A {\n    long f(int a, int b, long c) {\n        long ˇtotal = a * b;\n        return total * c;\n    }\n}\n",
                "class A {\n    long f(int a, int b, long c) {\n        return ˇ(long) (a * b) * c;\n    }\n}\n",
            ),
            (
                "class A {\n    void f(List<Item> items, int max) {\n        int ˇlimit = max - 1;\n        items.forEach(x -> check(x, limit));\n    }\n}\n",
                "class A {\n    void f(List<Item> items, int max) {\n        items.forEach(x -> check(x, ˇmax - 1));\n    }\n}\n",
            ),
            (
                "class A {\n    void f(List<Item> items) {\n        int ˇcount = items.size();\n        items.add(null);\n        use(count);\n    }\n}\n",
                "!`items.add(null)` is called on line 4",
            ),
            (
                "class A {\n    void f(int cˇount) {\n        use(count);\n    }\n}\n",
                "!`count` is a parameter",
            ),
        ],
    );
}

#[test]
fn in_python() {
    inlined(
        "python",
        &[
            // Only the functions of the language are known to change nothing.
            (
                "def f(box):\n    ˇx = box.get_next()\n    return x + x\n",
                "!`box.get_next()` may do something each time it is called, and `x` is used 2 times",
            ),
            (
                "def f(xs):\n    ˇsize = len(xs)\n    return size + size\n",
                "def f(xs):\n    return ˇlen(xs) + len(xs)\n",
            ),
            // Two names of one list.
            (
                "def f(items):\n    alias = items\n    ˇvalue = items[0]\n    alias.pop(0)\n    return value\n",
                "!`alias.pop(0)` is called on line 4, before `value` is used on line 5",
            ),
            (
                "def f(items, other):\n    ˇvalue = items[0]\n    other[0] = 5\n    return value\n",
                "!`other[0]` is assigned on line 3, before `value` is used on line 4",
            ),
            (
                "def f(flag):\n    if flag:\n        ˇx = 1\n    return x\n",
                "!`x` is used on line 4, which is not always reached through its declaration",
            ),
            (
                "def f(a, b):\n    ˇtotal = a + b  # total of both\n    print(\"total\", total)\n    return total ** 2\n",
                "def f(a, b):\n    # total of both\n    print(\"total\", ˇa + b)\n    return (a + b) ** 2\n",
            ),
            (
                "def f(a, b):\n    ˇtotal = (a +\n        b)\n    use(total)\n    return total\n",
                "def f(a, b):\n    use(ˇa +\n        b)\n    return (a +\n        b)\n",
            ),
            (
                "def f(a, xs):\n    ˇtotal = sum(x * a for x in xs)\n    xs.append(a)\n    return total\n",
                "!`xs.append(a)` is called on line 3, before `total` is used on line 4",
            ),
            (
                "def f(user):\n    ˇbuyer = user\n    user.rename()\n    return buyer\n",
                "def f(user):\n    user.rename()\n    return ˇuser\n",
            ),
            // The call would come after what it may change was read, or not at all.
            (
                "def f(box, xs):\n    ˇtotal = box.bump()\n    xs.append(box.value * total)\n",
                "!is read on line 3, before `total` is used, and `box.bump()` may change it",
            ),
            (
                "def f(box, xs):\n    ˇtotal = box.bump()\n    if not xs:\n        return\n    print(total)\n",
                "!`box.bump()` would no longer be called every time",
            ),
            (
                "def f(box, xs):\n    ˇtotal = box.bump()\n    for x in range(3):\n        break\n    print(total)\n",
                "def f(box, xs):\n    for x in range(3):\n        break\n    print(ˇbox.bump())\n",
            ),
            // The name of an argument is no variable.
            (
                "def f(a, b):\n    ˇorder = Order(total=a)\n    total = b\n    return order, total\n",
                "def f(a, b):\n    total = b\n    return ˇOrder(total=a), total\n",
            ),
            (
                "def f(user):\n    ˇname = user[\"name\"]\n    return f\"{name}!\"\n",
                "!cannot be written inside of the string on line 3",
            ),
            (
                "def f(a):\n    ˇsmall = a < 5\n    return small == True\n",
                "def f(a):\n    return ˇ(a < 5) == True\n",
            ),
            (
                "ˇtotal = 1\nprint(total)\n",
                "!`total` is not a variable of a function",
            ),
            (
                "def f(items):\n    ˇx = []\n    for item in items:\n        x.append(item)\n",
                "!`[]` makes something new each time",
            ),
        ],
    );
}

#[test]
fn in_rust() {
    inlined(
        "rust",
        &[
            (
                "fn f() -> u32 {\n    let ˇx: i64 = -1;\n    x.count_ones()\n}\n",
                "fn f() -> u32 {\n    ˇ(-1_i64).count_ones()\n}\n",
            ),
            (
                "fn f() -> u32 {\n    let ˇx: i64 = 1 << 3;\n    x.count_ones()\n}\n",
                "fn f() -> u32 {\n    ˇ(1_i64 << 3).count_ones()\n}\n",
            ),
            (
                "fn f(total: u32) {\n    let ˇdouble = total * 2;\n    println!(\"{double}\");\n}\n",
                "!`double` is read inside of the string on line 3",
            ),
            (
                "impl A {\n    fn f(&self) -> usize {\n        let ˇname = &self.name;\n        name.len() + count(name)\n    }\n}\n",
                "impl A {\n    fn f(&self) -> usize {\n        ˇself.name.len() + count(&self.name)\n    }\n}\n",
            ),
            (
                "fn f(a: u32) -> u64 {\n    let ˇb = a + 1;\n    b as u64\n}\n",
                "fn f(a: u32) -> u64 {\n    ˇ(a + 1) as u64\n}\n",
            ),
            (
                "fn f(x: u32) -> Item {\n    let ˇprice = x + 1;\n    Item { price }\n}\n",
                "fn f(x: u32) -> Item {\n    Item { price: ˇx + 1 }\n}\n",
            ),
            (
                "fn f() {\n    let mut ˇx = 1;\n    use_it(x);\n}\n",
                "!`x` is `mut`",
            ),
        ],
    );
}

#[test]
fn in_typescript() {
    inlined(
        "typescript",
        &[
            (
                "function f(flag: boolean) {\n  if (flag) {\n    var ˇx = 1;\n  }\n  return x;\n}\n",
                "!`x` is used on line 5, which is not always reached through its declaration",
            ),
            (
                "function f(a: any, b: any, c: any) {\n  const ˇx = a || b;\n  return x ?? c;\n}\n",
                "function f(a: any, b: any, c: any) {\n  return ˇ(a || b) ?? c;\n}\n",
            ),
            (
                "function f(a: any, b: any, c: any) {\n  const ˇx = a ?? b;\n  return c && x;\n}\n",
                "function f(a: any, b: any, c: any) {\n  return c && ˇ(a ?? b);\n}\n",
            ),
            (
                "function f(a: number, b: number) {\n  const ˇtotal = a + b;\n  return { total };\n}\n",
                "function f(a: number, b: number) {\n  return { total: ˇa + b };\n}\n",
            ),
            (
                "function f() {\n  const ˇg = () => 1;\n  return g();\n}\n",
                "function f() {\n  return ˇ(() => 1)();\n}\n",
            ),
            // The body of the arrow function would start with a brace.
            (
                "const f = (a) => {\n  const ˇp = { a };\n  p.run();\n};\n",
                "const f = (a) => {\n  ˇ({ a }).run();\n};\n",
            ),
            (
                "function f(a) {\n  const ˇoptions = { a };\n  return () => options;\n}\n",
                "!makes something new each time",
            ),
            (
                "async function f(id) {\n  const ˇuser = await load(id);\n  return user.name;\n}\n",
                "async function f(id) {\n  return ˇ(await load(id)).name;\n}\n",
            ),
        ],
    );
}

#[test]
fn in_c_and_cpp() {
    inlined(
        "c",
        &[
            (
                "int f(int a, int b) {\n    int ˇtotal = a + b;\n    return total * 2;\n}\n",
                "int f(int a, int b) {\n    return ˇ(a + b) * 2;\n}\n",
            ),
            (
                "double f(void) {\n    double ˇhalf = 1;\n    return half / 2;\n}\n",
                "double f(void) {\n    return ˇ(double) 1 / 2;\n}\n",
            ),
            (
                "void f(int a) {\n    int ˇb = a;\n    read(&b);\n}\n",
                "!`b` is changed on line 3",
            ),
        ],
    );
    inlined(
        "cpp",
        &[
            (
                "void f(Box &box) {\n    int ˇvalue = box.value;\n    lift(value);\n}\n",
                "!`value` may be taken by reference on line 3, and `box.value` is no variable of its own",
            ),
            (
                "static void lift(int &x) { x += 3; }\n\nvoid f(int a) {\n    int ˇsum = a + 1;\n    lift(sum);\n}\n",
                "!`sum` may be taken by reference on line 5, and `a + 1` is no variable of its own",
            ),
            (
                "void f(int a) {\n    auto ˇsum = a + 1;\n    use(sum);\n}\n",
                "void f(int a) {\n    use(ˇa + 1);\n}\n",
            ),
            (
                "static int twice(int x) { return x * 2; }\n\nint f(Box &box) {\n    auto ˇvalue = box.value;\n    return twice(value);\n}\n",
                "static int twice(int x) { return x * 2; }\n\nint f(Box &box) {\n    return twice(ˇbox.value);\n}\n",
            ),
            (
                "int f() {\n    static int ˇcount = 1;\n    return count;\n}\n",
                "!`count` is `static`",
            ),
            (
                "bool f(int a) {\n    auto ˇsmall = a < 5;\n    return !small;\n}\n",
                "bool f(int a) {\n    return !ˇ(a < 5);\n}\n",
            ),
        ],
    );
}
