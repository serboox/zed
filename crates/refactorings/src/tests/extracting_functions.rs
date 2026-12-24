use super::*;

fn extracted(grammar: &str, cases: &[(&str, &str)]) {
    check(Refactoring::ExtractFunction, grammar, cases);
}

#[test]
fn in_go() {
    extracted(
        "go",
        &[
            // The new method would get a copy of `c` to change.
            (
                "package p\n\ntype C struct{ n int }\n\nfunc (c C) f() int {\n\t«c.n++»\n\treturn c.n\n}\n",
                "!`c` is changed on line 6, and the new method would change a copy of its own",
            ),
            (
                "package p\n\ntype C struct{ n int }\n\nfunc (c *C) f() int {\n\t«c.n++»\n\treturn c.n\n}\n",
                "package p\n\ntype C struct{ n int }\n\nfunc (c *C) f() int {\n\tc.«extracted»()\n\treturn c.n\n}\n\nfunc (c *C) «extracted»() {\n\tc.n++\n}\n",
            ),
            (
                "package p\n\nfunc f(data []byte) int {\n\tvar size int\n\t«read(data, &size)»\n\treturn size\n}\n",
                "package p\n\nfunc f(data []byte) int {\n\tvar size int\n\tsize = «extracted»(data, size)\n\treturn size\n}\n\nfunc «extracted»(data []byte, size int) int {\n\tread(data, &size)\n\treturn size\n}\n",
            ),
            // `p` leads to the `size` of this function and not to a copy of it.
            (
                "package p\n\nfunc f(size int) {\n\tp := &size\n\t«*p = 5\n\tuse(size)»\n}\n",
                "!`size` can be reached by something else too",
            ),
            // Go may call `bump` before it looks at `value`, and would not after a call.
            (
                "package p\n\nfunc f(box *Box) int {\n\treturn «box.value» + box.bump()\n}\n",
                "!`box.bump()` is called on line 4, and nothing says whether that comes before `box.value`",
            ),
            // A constant takes the type that its place asks for.
            (
                "package p\n\nfunc f() int64 {\n\treturn «1»\n}\n",
                "package p\n\nfunc f() int64 {\n\treturn «extracted»()\n}\n\nfunc «extracted»() int64 {\n\treturn 1\n}\n",
            ),
            (
                "package p\n\nfunc f(size float64) bool {\n\treturn size > «10 * 2»\n}\n",
                "package p\n\nfunc f(size float64) bool {\n\treturn size > «extracted»()\n}\n\nfunc «extracted»() float64 {\n\treturn 10 * 2\n}\n",
            ),
            (
                "package p\n\nfunc f() {\n\tuse(«1»)\n}\n",
                "!No declaration says the type of `1`",
            ),
            // `Add` changes a copy, which has to come back.
            (
                "package a\n\ntype Counter struct{ n int }\n\nfunc (c *Counter) Add() { c.n++ }\n\nfunc f(c Counter) int {\n\t«c.Add()»\n\treturn c.n\n}\n",
                "package a\n\ntype Counter struct{ n int }\n\nfunc (c *Counter) Add() { c.n++ }\n\nfunc f(c Counter) int {\n\tc = «extracted»(c)\n\treturn c.n\n}\n\nfunc «extracted»(c Counter) Counter {\n\tc.Add()\n\treturn c\n}\n",
            ),
            // A variable that nothing reads is only allowed as a parameter.
            (
                "package a\n\nfunc f(a int) {\n\t«a = 5\n\tdone()»\n}\n",
                "package a\n\nfunc f(a int) {\n\t«extracted»(a)\n}\n\nfunc «extracted»(a int) {\n\ta = 5\n\tdone()\n}\n",
            ),
            (
                "package a\n\nfunc f(b int) {\n\tif b > 0 {\n\t\t«use(b)\n\t\tb := 5\n\t\tuse(b)»\n\t}\n}\n",
                "!`b` is declared again in the selection",
            ),
            // A method with its receiver, and a variable that is needed after.
            (
                "package a\n\nfunc (o *Order) Total(rate float64) float64 {\n\tsum := 0.0\n\t«for _, item := range o.Items {\n\t\t// The price of one.\n\t\tsum += item.Price\n\t}»\n\treturn sum * rate\n}\n",
                "package a\n\nfunc (o *Order) Total(rate float64) float64 {\n\tsum := 0.0\n\tsum = o.«extracted»(sum)\n\treturn sum * rate\n}\n\nfunc (o *Order) «extracted»(sum float64) float64 {\n\tfor _, item := range o.Items {\n\t\t// The price of one.\n\t\tsum += item.Price\n\t}\n\treturn sum\n}\n",
            ),
            (
                "package a\n\nfunc f(a, b int) int {\n\t«x := a + b\n\ty := a - b\n»\treturn x * y\n}\n\nfunc g() {}\n",
                "package a\n\nfunc f(a, b int) int {\n\tx, y := «extracted»(a, b)\n\treturn x * y\n}\n\nfunc «extracted»(a int, b int) (int, int) {\n\tx := a + b\n\ty := a - b\n\treturn x, y\n}\n\nfunc g() {}\n",
            ),
            // Every way through it returns.
            (
                "package a\n\nfunc f(a int) (int, error) {\n\tuse(a)\n\t«if a > 1 {\n\t\treturn 0, errors.New(\"a\")\n\t}\n\treturn a, nil»\n}\n",
                "package a\n\nfunc f(a int) (int, error) {\n\tuse(a)\n\treturn «extracted»(a)\n}\n\nfunc «extracted»(a int) (int, error) {\n\tif a > 1 {\n\t\treturn 0, errors.New(\"a\")\n\t}\n\treturn a, nil\n}\n",
            ),
            (
                "package a\n\nfunc f(a, b int) int {\n\treturn «a * 2» + b\n}\n",
                "package a\n\nfunc f(a, b int) int {\n\treturn «extracted»(a) + b\n}\n\nfunc «extracted»(a int) int {\n\treturn a * 2\n}\n",
            ),
            // `:=` sets an error that was there before.
            (
                "package a\n\nfunc f(a int) error {\n\t_, err := first(a)\n\t«b, err := second(a)»\n\tuse(b)\n\treturn err\n}\n\nfunc second(a int) (string, error) { return \"\", nil }\n",
                "package a\n\nfunc f(a int) error {\n\t_, err := first(a)\n\tb, err := «extracted»(a)\n\tuse(b)\n\treturn err\n}\n\nfunc «extracted»(a int) (string, error) {\n\tb, err := second(a)\n\treturn b, err\n}\n\nfunc second(a int) (string, error) { return \"\", nil }\n",
            ),
            // The new variable is declared, the old one of the block around is not hidden.
            (
                "package a\n\nfunc f(a int) int {\n\tcount := 0\n\tif a > 1 {\n\t\t«count++\n\t\tx := a * 2»\n\t\tuse(x)\n\t}\n\treturn count\n}\n",
                "package a\n\nfunc f(a int) int {\n\tcount := 0\n\tif a > 1 {\n\t\tvar x int\n\t\tcount, x = «extracted»(count, a)\n\t\tuse(x)\n\t}\n\treturn count\n}\n\nfunc «extracted»(count int, a int) (int, int) {\n\tcount++\n\tx := a * 2\n\treturn count, x\n}\n",
            ),
        ],
    );
    extracted(
        "go",
        &[
            (
                "package a\n\nfunc f(a int) error {\n\t«if a > 1 {\n\t\treturn wrong\n\t}»\n\tuse(a)\n\treturn nil\n}\n",
                "!There is a `return` on line 5",
            ),
            (
                "package a\n\nfunc f(items []int) {\n\tfor _, item := range items {\n\t\t«if item > 1 {\n\t\t\tbreak\n\t\t}»\n\t\tuse(item)\n\t}\n}\n",
                "!There is a `break` on line 6",
            ),
            (
                "package a\n\nfunc f(a int) {\n\tuse(«a)\n\tuse(a)»\n}\n",
                "!The selection holds only a part of the statement on line 4",
            ),
            (
                "package a\n\nfunc f() {\n\tx := lib.Load()\n\t«use(x)»\n}\n",
                "!No declaration says the type of `x`",
            ),
            (
                "package a\n\nfunc f(total int) {\n\t«go func() {\n\t\ttotal++\n\t}()»\n\tuse(total)\n}\n",
                "!`total` is changed inside of a function in the selection",
            ),
            (
                "package a\n\nfunc f[T any](a T) {\n\t«use(a)»\n}\n",
                "!`T` is a type",
            ),
            (
                "package a\n\nfunc f() {\n\t«defer done()\n\tuse(1)»\n}\n",
                "!There is a `defer` on line 4",
            ),
        ],
    );
}

#[test]
fn with_types_that_other_files_declare() {
    let (text, selections) = unmarked(
        "package a\n\nfunc (s *Server) Run(id int) error {\n\t«user, err := s.load(id)»\n\tif err != nil {\n\t\treturn err\n\t}\n\treturn save(user)\n}\n",
    );
    let made = |others: &[Arc<str>]| {
        let (rewrite, missed) = worked_out_with(
            others,
            Refactoring::ExtractFunction,
            "go",
            text.clone(),
            "\t".to_string(),
            selections[0].clone(),
        );
        let edits = rewrite.map(|rewrite| {
            rewrite
                .edits
                .into_iter()
                .map(|edit| edit.text)
                .collect::<Vec<_>>()
        });
        (edits, missed)
    };
    let (edits, missed) = made(&[]);
    assert!(edits.is_err_and(|why| why.contains("No declaration says the type of `user`")));
    assert_eq!(missed, ["load"]);

    let other = "package a\n\ntype Server struct{}\n\nfunc (s *Server) load(id int) (*User, error) {\n\treturn nil, nil\n}\n";
    let (edits, _) = made(&[Arc::from(other)]);
    assert_eq!(
        edits,
        Ok(vec![
            "user, err := s.extracted(id)".to_string(),
            "\n\nfunc (s *Server) extracted(id int) (*User, error) {\n\tuser, err := s.load(id)\n\treturn user, err\n}".to_string(),
        ])
    );
}

#[test]
fn in_java() {
    extracted(
        "java",
        &[
            (
                "class C {\n    int f() {\n        int x = 0;\n        try {\n            «x = 1;\n            check();»\n        } finally {\n            use(x);\n        }\n        return 0;\n    }\n}\n",
                "!`x` is changed in the selection and read on line 8",
            ),
            // Nobody asks for `x` where the exception leads.
            (
                "class C {\n    void f() {\n        int x = 0;\n        try {\n            «x = 1;\n            check();»\n            use(x);\n        } catch (Error error) {\n            stop();\n        }\n    }\n}\n",
                "class C {\n    void f() {\n        int x = 0;\n        try {\n            x = «extracted»();\n            use(x);\n        } catch (Error error) {\n            stop();\n        }\n    }\n\n    private int «extracted»() throws Error {\n        int x;\n        x = 1;\n        check();\n        return x;\n    }\n}\n",
            ),
            (
                "class C {\n    int f(int a) {\n        «use(a);\n        int y;»\n        y = a;\n        return y;\n    }\n}\n",
                "!`y` is used after the selection, and not every way through the selection gives it a value",
            ),
            // The class ends on the same line.
            (
                "class C { int f(int a) { return «a + 1»; } }\n",
                "class C { int f(int a) { return «extracted»(a); }\n\nprivate int «extracted»(int a) {\n    return a + 1;\n} }\n",
            ),
            (
                "class A {\n    static void f(List<String> names, int limit) throws IOException {\n        «for (String name : names) {\n            if (name.length() > limit) break;\n            write(name);\n        }»\n    }\n}\n",
                "class A {\n    static void f(List<String> names, int limit) throws IOException {\n        «extracted»(names, limit);\n    }\n\n    private static void «extracted»(List<String> names, int limit) throws IOException {\n        for (String name : names) {\n            if (name.length() > limit) break;\n            write(name);\n        }\n    }\n}\n",
            ),
            (
                "class A {\n    int f(int a) {\n        «var b = a * 2;»\n        return b + 1;\n    }\n}\n",
                "class A {\n    int f(int a) {\n        int b = «extracted»(a);\n        return b + 1;\n    }\n\n    private int «extracted»(int a) {\n        var b = a * 2;\n        return b;\n    }\n}\n",
            ),
            (
                "class A {\n    int f(int a) {\n        «int b = a * 2;\n        int c = a * 3;»\n        return b + c;\n    }\n}\n",
                "!`b` and `c` are needed after the selection, and a function gives back only one value",
            ),
            (
                "class A {\n    int f(int a) {\n        int b;\n        «if (a > 1) b = 1; else b = 2;»\n        return b;\n    }\n}\n",
                "!`b` may have no value yet where the selection starts",
            ),
        ],
    );
}

#[test]
fn in_python() {
    extracted(
        "python",
        &[
            (
                "x = 0\n\ndef f():\n    global x\n    «x = 1»\n    return x\n",
                "!`x` is `global` here, and the new function would assign a variable of its own",
            ),
            (
                "def f():\n    x = 0\n    def g():\n        nonlocal x\n        «x = 1»\n    g()\n    return x\n",
                "!`x` is `nonlocal` here, and the new function would assign a variable of its own",
            ),
            // The exception comes before `x` is given back.
            (
                "def f():\n    x = 0\n    try:\n        «x = 1\n        int(\"bad\")»\n    except ValueError:\n        return x\n",
                "!`x` is changed in the selection and read on line 7",
            ),
            // The generator looks at `k` when somebody goes through it.
            (
                "def f(xs, k):\n    «g = (x * k for x in xs)»\n    k = 2\n    return sum(g)\n",
                "!`k` is used by a function in the selection and changed on line 3",
            ),
            // `x` is not handed over: it may have no value yet, and nothing here reads it.
            (
                "def f(a, xs):\n    if a:\n        x = 1\n        use(x)\n    «for y in xs:\n        x = y * 2»\n    return a\n",
                "def f(a, xs):\n    if a:\n        x = 1\n        use(x)\n    «extracted»(xs)\n    return a\n\n\ndef «extracted»(xs):\n    for y in xs:\n        x = y * 2\n",
            ),
            (
                "def f(a):\n    if a:\n        x = 1\n    «use(x)\n    use(a)»\n",
                "!`x` may have no value yet where the selection starts",
            ),
            (
                "class Cart:\n    def total(self, rate):\n        «# Both sums.\n        net = sum(self.prices)\n        tax = net * rate»\n        return net + tax\n\n    def other(self):\n        pass\n",
                "class Cart:\n    def total(self, rate):\n        net, tax = self.«extracted»(rate)\n        return net + tax\n\n    def «extracted»(self, rate):\n        # Both sums.\n        net = sum(self.prices)\n        tax = net * rate\n        return net, tax\n\n    def other(self):\n        pass\n",
            ),
            (
                "def f(items):\n    text = \"\"\n    «for item in items:\n        text += \"\"\"\n  {item}\n\"\"\"»\n    return text\n\n\nf([])\n",
                "def f(items):\n    text = \"\"\n    text = «extracted»(items, text)\n    return text\n\n\ndef «extracted»(items, text):\n    for item in items:\n        text += \"\"\"\n  {item}\n\"\"\"\n    return text\n\n\nf([])\n",
            ),
            (
                "async def f(id):\n    «user = await load(id)»\n    return user\n",
                "async def f(id):\n    user = await «extracted»(id)\n    return user\n\n\nasync def «extracted»(id):\n    user = await load(id)\n    return user\n",
            ),
            (
                "def f(a):\n    «if a:\n        x = 1»\n    if a:\n        return x\n",
                "!not every way through the selection gives it a value",
            ),
            (
                "def f(a):\n    «if a:\n        x = 1\n    else:\n        x = 2»\n    return x\n",
                "def f(a):\n    x = «extracted»(a)\n    return x\n\n\ndef «extracted»(a):\n    if a:\n        x = 1\n    else:\n        x = 2\n    return x\n",
            ),
            (
                "def f(a):\n    «yield a»\n",
                "!There is a `yield` on line 2",
            ),
        ],
    );
}

#[test]
fn in_rust() {
    extracted(
        "rust",
        &[
            // The `return` would leave the new function and not this one.
            (
                "fn f(flag: bool) -> i32 {\n    let x: i32 = «if flag { return 1; } else { 2 }»;\n    x + 10\n}\n",
                "!There is a `return` on line 2",
            ),
            (
                "fn f(order: &Order) -> usize {\n    «order.items».len()\n}\n",
                "!A function cannot give `order.items` away",
            ),
            (
                "struct Shelf { items: Vec<u32> }\n\nimpl Shelf {\n    fn sum(&mut self, rate: u32) -> u32 {\n        let mut total: u32 = 0;\n        «for item in &self.items {\n            total += item * rate;\n        }»\n        println!(\"{total}\");\n        total\n    }\n}\n",
                "struct Shelf { items: Vec<u32> }\n\nimpl Shelf {\n    fn sum(&mut self, rate: u32) -> u32 {\n        let mut total: u32 = 0;\n        total = self.«extracted»(total, rate);\n        println!(\"{total}\");\n        total\n    }\n\n    fn «extracted»(&self, mut total: u32, rate: u32) -> u32 {\n        for item in &self.items {\n            total += item * rate;\n        }\n        total\n    }\n}\n",
            ),
            // The end of the function, where `?` means the same.
            (
                "fn f(path: &str) -> Result<u32, Error> {\n    let count: u32 = 1;\n    «let text = read(path)?;\n    Ok(parse(&text) + count)»\n}\n",
                "fn f(path: &str) -> Result<u32, Error> {\n    let count: u32 = 1;\n    «extracted»(path, count)\n}\n\nfn «extracted»(path: &str, count: u32) -> Result<u32, Error> {\n    let text = read(path)?;\n    Ok(parse(&text) + count)\n}\n",
            ),
            (
                "fn f(path: &str) -> Result<u32, Error> {\n    «let text: String = read(path)?;»\n    Ok(parse(&text))\n}\n",
                "!There is a `?` on line 2",
            ),
            (
                "fn f(a: u32) -> u32 {\n    let mut x: u32 = 1;\n    «x += a;\n    let mut y: u32 = x * 2;»\n    y += 1;\n    x + y\n}\n",
                "fn f(a: u32) -> u32 {\n    let mut x: u32 = 1;\n    let mut y;\n    (x, y) = «extracted»(x, a);\n    y += 1;\n    x + y\n}\n\nfn «extracted»(mut x: u32, a: u32) -> (u32, u32) {\n    x += a;\n    let mut y: u32 = x * 2;\n    (x, y)\n}\n",
            ),
            // Lent where it is needed after, given away where it is not.
            (
                "fn f(names: Vec<String>, last: String) {\n    «println!(\"{}\", names.len());\n    keep(last);»\n    keep(names);\n}\n",
                "fn f(names: Vec<String>, last: String) {\n    «extracted»(&names, last);\n    keep(names);\n}\n\nfn «extracted»(names: &Vec<String>, last: String) {\n    println!(\"{}\", names.len());\n    keep(last);\n}\n",
            ),
        ],
    );
}

#[test]
fn in_the_scripts() {
    extracted(
        "javascript",
        &[
            (
                "function f() {\n  let x = 0;\n  try {\n    «x = 1;\n    check();»\n  } catch (error) {\n    report(error);\n  }\n  return x;\n}\n",
                "!`x` is changed in the selection and read on line 9",
            ),
            (
                "function f(a) {\n  const add = (d) => {\n    «a += d;\n    return a;»\n  };\n  add(1);\n  return a;\n}\n",
                "!`a` is changed in the selection and belongs to a function further out",
            ),
            // `add` would change the `sum` of the new function and not the one of this function.
            (
                "function f() {\n  «let sum = 1;\n  const add = (d) => {\n    sum += d;\n  };»\n  add(2);\n  return sum;\n}\n",
                "!`sum` is changed inside of a function in the selection",
            ),
            // `get` would answer with the `a` of this function.
            (
                "function f(a) {\n  const get = () => a;\n  «a = 5;\n  use(get());»\n  return a;\n}\n",
                "!`a` can be reached by something else too",
            ),
            // `add` changes the `a` of this function and not the one of the new function.
            (
                "function f(a) {\n  const add = (d) => {\n    a += d;\n  };\n  «add(1);\n  use(a);»\n}\n",
                "!`a` can be reached by something else too",
            ),
            (
                "function f() {\n  for (let i = 0; i < 3; «i++») {\n    use(i);\n  }\n}\n",
                "!`i++` changes `i`, which is used after it",
            ),
        ],
    );
    extracted(
        "typescript",
        &[
            // `g` would see its own `x` for ever.
            (
                "function f() {\n  let x = 1;\n  «const g = () => x;»\n  x = 2;\n  return g();\n}\n",
                "!`x` is used by a function in the selection and changed on line 4",
            ),
            (
                "class Cart {\n  total(rate: number): number {\n    «const net: number = this.net();\n    const tax = net * rate;»\n    return net + tax;\n  }\n}\n",
                "class Cart {\n  total(rate: number): number {\n    const { net, tax } = this.«extracted»(rate);\n    return net + tax;\n  }\n\n  private «extracted»(rate: number) {\n    const net: number = this.net();\n    const tax = net * rate;\n    return { net, tax };\n  }\n}\n",
            ),
            // An old variable and a new one.
            (
                "function f(a: number) {\n  let x = 1;\n  «x += a;\n  const y = x * 2;»\n  return x + y;\n}\n",
                "function f(a: number) {\n  let x = 1;\n  let y;\n  ({ x, y } = «extracted»(x, a));\n  return x + y;\n}\n\nfunction «extracted»(x: number, a: number) {\n  x += a;\n  const y = x * 2;\n  return { x, y };\n}\n",
            ),
            // What a closure captures is handed over.
            (
                "export function f(items: string[], prefix: string) {\n  return items.map((item: string) => {\n    «const name = prefix + item;\n    log(name);»\n    return name;\n  });\n}\n",
                "export function f(items: string[], prefix: string) {\n  return items.map((item: string) => {\n    const name = «extracted»(prefix, item);\n    return name;\n  });\n}\n\nfunction «extracted»(prefix: string, item: string) {\n  const name = prefix + item;\n  log(name);\n  return name;\n}\n",
            ),
            (
                "class A extends B {\n  constructor() {\n    «super();\n    run();»\n  }\n}\n",
                "!There is a call of another constructor on line 3",
            ),
            (
                "class A {\n  readonly a: number;\n  constructor() {\n    «this.a = 1;»\n  }\n}\n",
                "!The selection sets fields",
            ),
            (
                "function f(this: Cart) {\n  «log(this.size);»\n}\n",
                "!`this` would mean something else",
            ),
        ],
    );
    extracted(
        "javascript",
        &[(
            "const f = async (id) => {\n  let user = null;\n  «user = await load(id);»\n  return user.name;\n};\n",
            "const f = async (id) => {\n  let user = null;\n  user = await «extracted»(id);\n  return user.name;\n};\n\nasync function «extracted»(id) {\n  let user;\n  user = await load(id);\n  return user;\n}\n",
        )],
    );
}

#[test]
fn in_c_and_cpp() {
    extracted(
        "c",
        &[
            // C knows a function only from its declaration on, so it stands in front.
            (
                "#include <stdio.h>\n\n/* Prints. */\nint f(const char *name, int values[3], int count) {\n    int sum = 0;\n    «for (int i = 0; i < count; i++) {\n        printf(\"%s\", name);\n        sum += values[i];\n    }»\n    return sum;\n}\n",
                "#include <stdio.h>\n\nstatic int «extracted»(int count, const char *name, int sum, int values[3]) {\n    for (int i = 0; i < count; i++) {\n        printf(\"%s\", name);\n        sum += values[i];\n    }\n    return sum;\n}\n\n/* Prints. */\nint f(const char *name, int values[3], int count) {\n    int sum = 0;\n    sum = «extracted»(count, name, sum, values);\n    return sum;\n}\n",
            ),
            // A loop made by a macro reads like a function.
            (
                "void f(int a) {\n    int sum = 0;\n    for_each(item, a) {\n        «sum += item * a;»\n        use(sum);\n    }\n}\n",
                "!`item` is declared by the macro around the selection",
            ),
            (
                "void f(int a) {\n    int sum = 0;\n    for_each(a) {\n        «sum += a;»\n        use(sum);\n    }\n}\n",
                "static int «extracted»(int sum, int a) {\n    sum += a;\n    return sum;\n}\n\nvoid f(int a) {\n    int sum = 0;\n    for_each(a) {\n        sum = «extracted»(sum, a);\n        use(sum);\n    }\n}\n",
            ),
            (
                "void f(int a) {\n    «if (a) goto end;»\nend:\n    return;\n}\n",
                "!There is a `goto` on line 2",
            ),
        ],
    );
    extracted(
        "cpp",
        &[
            // Here the new function changes the variable itself.
            (
                "int f() {\n    int x = 0;\n    try {\n        «x = 1;\n        check();»\n    } catch (...) {\n        return x;\n    }\n    return 0;\n}\n",
                "static void «extracted»(int &x) {\n    x = 1;\n    check();\n}\n\nint f() {\n    int x = 0;\n    try {\n        «extracted»(x);\n    } catch (...) {\n        return x;\n    }\n    return 0;\n}\n",
            ),
            (
                "void f(std::vector<int> &xs, int middle) {\n    «std::sort(xs.begin(), xs.end(), [&](int a, int b) { return a - middle < b - middle; });»\n}\n",
                "static void «extracted»(std::vector<int> &xs, int middle) {\n    std::sort(xs.begin(), xs.end(), [&](int a, int b) { return a - middle < b - middle; });\n}\n\nvoid f(std::vector<int> &xs, int middle) {\n    «extracted»(xs, middle);\n}\n",
            ),
            (
                "void f(int size) {\n    int &same = size;\n    «same = 5;\n    use(size + 1);»\n}\n",
                "static void «extracted»(int &same, int &size) {\n    same = 5;\n    use(size + 1);\n}\n\nvoid f(int size) {\n    int &same = size;\n    «extracted»(same, size);\n}\n",
            ),
            (
                "int f(Node *node) {\n    «node = node->next;»\n    return node->value;\n}\n",
                "static void «extracted»(Node * &node) {\n    node = node->next;\n}\n\nint f(Node *node) {\n    «extracted»(node);\n    return node->value;\n}\n",
            ),
            (
                "void f(Box &box) {\n    «lift(box.value);\n    use(1);»\n    use(box);\n}\n",
                "static void «extracted»(Box &box) {\n    lift(box.value);\n    use(1);\n}\n\nvoid f(Box &box) {\n    «extracted»(box);\n    use(box);\n}\n",
            ),
            // The reference would outlive a copy of `a`.
            (
                "int f(int a) {\n    «int &same = a;»\n    return same;\n}\n",
                "static int &«extracted»(int &a) {\n    int &same = a;\n    return same;\n}\n\nint f(int a) {\n    int &same = «extracted»(a);\n    return same;\n}\n",
            ),
            (
                "void f(Box &box) {\n    lift(«box.value»);\n}\n",
                "!`box.value` may be taken by reference here",
            ),
            // `fill` may take it by reference.
            (
                "int f() {\n    int size = 0;\n    «fill(size);»\n    return size;\n}\n",
                "static void «extracted»(int &size) {\n    fill(size);\n}\n\nint f() {\n    int size = 0;\n    «extracted»(size);\n    return size;\n}\n",
            ),
            (
                "void f(int rate) {\n    «later([&rate] { use(rate); });»\n}\n",
                "!`rate` is captured by reference in the selection",
            ),
            (
                "void f(Order &order) {\n    «order.items».push_back(1);\n}\n",
                "!`order.items` is changed here, and a function would give back a copy of it",
            ),
            (
                "int f(std::vector<int> items) {\n    int sum = 0;\n    «sum += items.size();\n    items.clear();»\n    return sum;\n}\n",
                "static void «extracted»(int &sum, std::vector<int> &items) {\n    sum += items.size();\n    items.clear();\n}\n\nint f(std::vector<int> items) {\n    int sum = 0;\n    «extracted»(sum, items);\n    return sum;\n}\n",
            ),
            (
                "void Shelf::sweep() {\n    «count = 1;»\n}\n",
                "!The new method would have to be declared in the class too",
            ),
        ],
    );
}
