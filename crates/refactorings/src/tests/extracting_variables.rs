use super::*;

fn extracted(grammar: &str, cases: &[(&str, &str)]) {
    check(Refactoring::ExtractVariable, grammar, cases);
}

#[test]
fn in_go() {
    extracted(
        "go",
        &[
            (
                "package a\n\nfunc f(ok bool, xs []int) bool {\n\treturn ok && «xs[0]» > 1\n}\n",
                "!`xs[0]` is only worked out after `ok` was looked at",
            ),
            (
                "package a\n\nfunc f(ok bool, a, b int) bool {\n\treturn ok && «a / b» > 1\n}\n",
                "!`a / b` is only worked out after `ok` was looked at",
            ),
            (
                "package a\n\nfunc f(ok bool, a int) bool {\n\treturn ok && «a / 2» > 1\n}\n",
                "package a\n\nfunc f(ok bool, a int) bool {\n\t«quotient» := a / 2\n\treturn ok && «quotient» > 1\n}\n",
            ),
            (
                "package a\n\nfunc total(order Order, rate int) int {\n\treturn («order.Price + order.Tax») * rate\n}\n",
                "package a\n\nfunc total(order Order, rate int) int {\n\t«sum» := order.Price + order.Tax\n\treturn «sum» * rate\n}\n",
            ),
            // Nothing is selected, and the same is asked for again in a block below.
            (
                "package a\n\nimport \"strings\"\n\nfunc show(title string) {\n\tfmt.Println(strings.ToˇLower(title))\n\tif ok {\n\t\tlog(strings.ToLower(title))\n\t}\n}\n",
                "package a\n\nimport \"strings\"\n\nfunc show(title string) {\n\t«lower» := strings.ToLower(title)\n\tfmt.Println(«lower»)\n\tif ok {\n\t\tlog(«lower»)\n\t}\n}\n",
            ),
            // Nobody knows what `GetName` does besides, so it is called as often as before.
            (
                "package a\n\nfunc show(user *User) {\n\tfmt.Println(user.GetˇName())\n\tif ok {\n\t\tlog(user.GetName())\n\t}\n}\n",
                "package a\n\nfunc show(user *User) {\n\t«name» := user.GetName()\n\tfmt.Println(«name»)\n\tif ok {\n\t\tlog(user.GetName())\n\t}\n}\n",
            ),
            (
                "package a\n\nimport \"strings\"\n\nfunc f(a string) string {\n\treturn «strings».ToLower(a)\n}\n",
                "!`strings` is not an expression with a value here",
            ),
            // The third place comes after an assignment, and the string only looks like one.
            (
                "package a\n\nfunc f(a, b int) {\n\tuse(\"a + b\", «a + b») // a + b\n\tuse(a+b)\n\ta = 5\n\tuse(a + b)\n}\n",
                "package a\n\nfunc f(a, b int) {\n\t«sum» := a + b\n\tuse(\"a + b\", «sum») // a + b\n\tuse(«sum»)\n\ta = 5\n\tuse(a + b)\n}\n",
            ),
            (
                "package a\n\nfunc f(a, b int) {\n\tuse(«a * b»)\n\t{\n\t\ta := 2\n\t\tuse(a * b)\n\t}\n}\n",
                "package a\n\nfunc f(a, b int) {\n\t«product» := a * b\n\tuse(«product»)\n\t{\n\t\ta := 2\n\t\tuse(a * b)\n\t}\n}\n",
            ),
            // The second turn of the loop sees another `n`.
            (
                "package a\n\nfunc f(n int) {\n\tuse(«n * 2»)\n\tfor i := 0; i < 3; i++ {\n\t\tuse(n * 2)\n\t\tn++\n\t}\n}\n",
                "package a\n\nfunc f(n int) {\n\t«product» := n * 2\n\tuse(«product»)\n\tfor i := 0; i < 3; i++ {\n\t\tuse(n * 2)\n\t\tn++\n\t}\n}\n",
            ),
            (
                "package a\n\nfunc f(items []int) {\n\tfor i := 0; i < «len(items)»; i++ {\n\t\tuse(items[i])\n\t}\n}\n",
                "package a\n\nfunc f(items []int) {\n\t«length» := len(items)\n\tfor i := 0; i < «length»; i++ {\n\t\tuse(items[i])\n\t}\n}\n",
            ),
            (
                "package a\n\nfunc f(a, b int) {\n\tsum := 1\n\tuse(«a + b», sum)\n}\n",
                "package a\n\nfunc f(a, b int) {\n\tsum := 1\n\t«sum2» := a + b\n\tuse(«sum2», sum)\n}\n",
            ),
            (
                "package a\n\nfunc f() {\n\ttime.Sleep(«5» * time.Second)\n}\n",
                "package a\n\nfunc f() {\n\tconst «number» = 5\n\ttime.Sleep(«number» * time.Second)\n}\n",
            ),
        ],
    );
    extracted(
        "go",
        &[
            (
                "package a\n\nfunc f(items []int) {\n\tfor i := 0; i < «len(items)»; i++ {\n\t\titems = append(items, i)\n\t}\n}\n",
                "!`items` is assigned on line 5",
            ),
            (
                "package a\n\nfunc f(user *User) {\n\tif user != nil && «user.Name» == \"a\" {\n\t\tuse(user)\n\t}\n}\n",
                "!`user.Name` is only worked out after `user != nil` was looked at",
            ),
            (
                "package a\n\nfunc f(a, b, c int) {\n\tuse(«a + b» * c)\n}\n",
                "!The selection is not a whole expression",
            ),
            (
                "package a\n\nfunc f(a int) {\n\t«a» = 5\n}\n",
                "!`a` is written to here",
            ),
            (
                "package a\n\nfunc f() {\n\tif x := load(); «x.Name» != \"\" {\n\t\tuse(x)\n\t}\n}\n",
                "!`x` is not known yet",
            ),
            (
                "package a\n\nfunc two() (int, error) { return 1, nil }\n\nfunc f() {\n\tuse(«two()»)\n}\n",
                "!`two()` gives 2 values back",
            ),
            (
                "package a\n\nfunc (s *Shelf) sweep() {}\n\nfunc f(s *Shelf) {\n\t«s.sweep()»\n}\n",
                "!`s.sweep()` gives nothing back",
            ),
            // On one line, and as a statement of its own.
            (
                "package a\n\nfunc f(a, b int) { use(«a + b») }\n",
                "package a\n\nfunc f(a, b int) { «sum» := a + b; use(«sum») }\n",
            ),
            // A variable of its own would be a copy of the structure, and the change would be lost.
            (
                "package a\n\ntype Shop struct {\n\tcfg Config\n}\n\nfunc (s *Shop) call(name string) {\n\t«s.cfg».Name = name\n\tuse(s.cfg.Name)\n}\n",
                "package a\n\ntype Shop struct {\n\tcfg Config\n}\n\nfunc (s *Shop) call(name string) {\n\t«cfg» := &s.cfg\n\t«cfg».Name = name\n\tuse(«cfg».Name)\n}\n",
            ),
            (
                "package a\n\nfunc (s *Shop) call(name string) {\n\t«s.cfg».Name = name\n}\n",
                "!`s.cfg` is changed on line 4, and a variable could be a copy of it",
            ),
            // Go may call `Next` before it looks at `count`.
            (
                "package a\n\nfunc f(in *Reader) {\n\tuse(«in.count», in.Next())\n}\n",
                "!`in.Next()` is called on line 4, so `in.count` is something else in front of the statement",
            ),
            (
                "package a\n\nfunc f(path string) {\n\t«load(path)»\n\tdone()\n}\n",
                "package a\n\nfunc f(path string) {\n\t«load2» := load(path)\n\tdone()\n}\n",
            ),
        ],
    );
}

#[test]
fn a_larger_expression_each_time() {
    let before = "package a\n\nfunc f(user User) {\n\tuse(user.Agˇe*2+1, 3)\n}\n";
    let made = |wider| made_of(Refactoring::ExtractVariable, "go", before, wider);
    assert_eq!(
        made(0),
        "package a\n\nfunc f(user User) {\n\t«age» := user.Age\n\tuse(«age»*2+1, 3)\n}\n"
    );
    assert_eq!(
        made(1),
        "package a\n\nfunc f(user User) {\n\t«product» := user.Age*2\n\tuse(«product»+1, 3)\n}\n"
    );
    assert_eq!(
        made(2),
        "package a\n\nfunc f(user User) {\n\t«sum» := user.Age*2+1\n\tuse(«sum», 3)\n}\n"
    );
    assert_eq!(made(4), "!There is no larger expression around the cursor");
}

#[test]
fn in_java() {
    extracted(
        "java",
        &[
            (
                "class C {\n    int f(int a) {\n        return «Math».max(a, 1);\n    }\n}\n",
                "!`Math` is not an expression with a value here",
            ),
            // Only a constant of the language fits into a `byte`.
            (
                "class C {\n    void f() {\n        byte x = «1»;\n    }\n}\n",
                "class C {\n    void f() {\n        byte «number» = 1;\n        byte x = «number»;\n    }\n}\n",
            ),
            (
                "class C {\n    void f() {\n        byte x = «1» + 2;\n    }\n}\n",
                "class C {\n    void f() {\n        final var «number» = 1;\n        byte x = «number» + 2;\n    }\n}\n",
            ),
            (
                "class A {\n    int f(Order order) {\n        return «order.getTotal()» * 2;\n    }\n}\n",
                "class A {\n    int f(Order order) {\n        var «total» = order.getTotal();\n        return «total» * 2;\n    }\n}\n",
            ),
            // A body without braces gets them.
            (
                "class A {\n    int f(Order order, int count) {\n        if (count > 0) return «order.total» / count;\n        return 0;\n    }\n}\n",
                "class A {\n    int f(Order order, int count) {\n        if (count > 0) {\n            var «total» = order.total;\n            return «total» / count;\n        }\n        return 0;\n    }\n}\n",
            ),
            // The parentheses belong to the `if`.
            (
                "class A {\n    void f(int a) {\n        if «(a > 1)» use(a);\n    }\n}\n",
                "class A {\n    void f(int a) {\n        var «condition» = a > 1;\n        if («condition») use(a);\n    }\n}\n",
            ),
            (
                "class A {\n    void f(List<Order> all) {\n        all.forEach(x -> print(«x.total»));\n    }\n}\n",
                "!Put the body of this lambda into braces first",
            ),
            (
                "class A {\n    void f(int a) {\n        switch (a) {\n            case «1 + 2»: use(a);\n        }\n    }\n}\n",
                "!is not an expression with a value here",
            ),
            (
                "class A {\n    void f() {\n        List<String> names = «new ArrayList<>()»;\n    }\n}\n",
                "class A {\n    void f() {\n        List<String> «arrayList» = new ArrayList<>();\n        List<String> names = «arrayList»;\n    }\n}\n",
            ),
            (
                "class A {\n    void f(Object o) {\n        if («o instanceof User user») use(user);\n    }\n}\n",
                "!`user` is declared in",
            ),
            // What a method changes is not looked at twice through one variable.
            (
                "class A {\n    void f(Order order) {\n        use(«order.total»);\n        order.recalculate();\n        use(order.total);\n    }\n}\n",
                "class A {\n    void f(Order order) {\n        var «total» = order.total;\n        use(«total»);\n        order.recalculate();\n        use(order.total);\n    }\n}\n",
            ),
        ],
    );
}

#[test]
fn in_python() {
    extracted(
        "python",
        &[
            // It would fail even where nobody has asked for it.
            (
                "def f(flag):\n    return 1 if flag else «1 / 0»\n",
                "!`1 / 0` is only worked out after `flag` was looked at",
            ),
            (
                "def f(a):\n    return 0 if a is None else «a + 1»\n",
                "!`a + 1` is only worked out after `a is None` was looked at",
            ),
            (
                "def f(flag, a):\n    return 0 if flag else «a + 1»\n",
                "def f(flag, a):\n    «total» = a + 1\n    return 0 if flag else «total»\n",
            ),
            (
                "def show(items):\n    for item in items:\n        print(item.priceˇ * 2, item.price)\n",
                "def show(items):\n    for item in items:\n        «price» = item.price\n        print(«price» * 2, «price»)\n",
            ),
            (
                "def f(a, b):\n    if a: return «b.size» + 1\n",
                "def f(a, b):\n    if a: «size» = b.size; return «size» + 1\n",
            ),
            (
                "def f():\n    use(«\"a\\n\"»)\n    use(\"b\\n\")\n    use(\"a\\n\")\n",
                "def f():\n    «text» = \"a\\n\"\n    use(«text»)\n    use(\"b\\n\")\n    use(«text»)\n",
            ),
            // The brackets of the call have kept these two lines together.
            (
                "def f(log, a):\n    log(«\"one %s \"\n        \"two\"», a)\n",
                "def f(log, a):\n    «text» = (\"one %s \"\n        \"two\")\n    log(«text», a)\n",
            ),
            (
                "def f(user):\n    return f\"{«user.name»}: user.name\"\n",
                "def f(user):\n    «name» = user.name\n    return f\"{«name»}: user.name\"\n",
            ),
            (
                "def f(items):\n    return sorted(items, key=lambda x: «x.size»)\n",
                "!`x` is not known yet",
            ),
            (
                "def f(queue):\n    while «queue.pop()»:\n        pass\n",
                "!is worked out again and again here",
            ),
            (
                "def f(a, b):\n    return b.x if a else «b.y»\n",
                "!`b.y` is only worked out after `a` was looked at",
            ),
            (
                "class A:\n    size = «load(1)» + 1\n",
                "!A variable here would become a member of the class",
            ),
        ],
    );
}

#[test]
fn in_rust() {
    extracted(
        "rust",
        &[
            // What a macro is given is read as expressions.
            (
                "impl Shelf {\n    fn show(&self) {\n        println!(\"{}\", «self.items.len() + 1»);\n    }\n}\n",
                "impl Shelf {\n    fn show(&self) {\n        let «sum» = self.items.len() + 1;\n        println!(\"{}\", «sum»);\n    }\n}\n",
            ),
            // Not moved out of what it belongs to.
            (
                "impl Shelf {\n    fn size(&self) -> usize {\n        «self.name».len()\n    }\n}\n",
                "impl Shelf {\n    fn size(&self) -> usize {\n        let «name» = &self.name;\n        «name».len()\n    }\n}\n",
            ),
            (
                "fn f(order: &mut Order, name: String) {\n    «order.buyer».name = name;\n}\n",
                "fn f(order: &mut Order, name: String) {\n    let «buyer» = &mut order.buyer;\n    «buyer».name = name;\n}\n",
            ),
            (
                "fn f(order: &Order) {\n    count(&«order.items»);\n    count(&order.items);\n}\n",
                "fn f(order: &Order) {\n    let «items» = &order.items;\n    count(«items»);\n    count(«items»);\n}\n",
            ),
            (
                "fn f(x: Option<Point>) -> u32 {\n    match x {\n        Some(q) => «q.y» * 2,\n        None => 0,\n    }\n}\n",
                "fn f(x: Option<Point>) -> u32 {\n    match x {\n        Some(q) => {\n            let «y» = q.y;\n            «y» * 2\n        },\n        None => 0,\n    }\n}\n",
            ),
            (
                "fn f(a: u8) {\n    «println!(\"{a}\")»;\n}\n",
                "!gives nothing back",
            ),
            (
                "fn f() -> u8 {\n    let a = «5» + 5;\n    a\n}\n",
                "fn f() -> u8 {\n    let «number» = 5;\n    let a = «number» + 5;\n    a\n}\n",
            ),
            (
                "fn f(items: &[u8]) {\n    let a = items.iter().map(|x| «*x + 1»).count();\n}\n",
                "fn f(items: &[u8]) {\n    let a = items.iter().map(|x| {\n        let «sum» = *x + 1;\n        «sum»\n    }).count();\n}\n",
            ),
        ],
    );
}

#[test]
fn in_typescript() {
    extracted(
        "typescript",
        &[
            (
                "function f(ready: boolean, user: User | undefined) {\n  return ready && «user.name»;\n}\n",
                "!`user.name` is only worked out after `ready` was looked at",
            ),
            (
                "function f(pair: number[]) {\n  const [left, «right»] = pair;\n  use(left, right);\n}\n",
                "!`right` is not an expression with a value here",
            ),
            (
                "const names = users.map(user => «user.name» + \"!\");\n",
                "const names = users.map(user => {\n  const «name» = user.name;\n  return «name» + \"!\";\n});\n",
            ),
            // This file ends no statement with a semicolon.
            (
                "function f(a, b) {\n  return { total: «a + b», text: `${a + b} a + b` }\n}\n",
                "function f(a, b) {\n  const «sum» = a + b\n  return { total: «sum», text: `${«sum»} a + b` }\n}\n",
            ),
            (
                "async function f(id: number) {\n  return («await load(id)»).name;\n}\n",
                "async function f(id: number) {\n  const «load2» = await load(id);\n  return «load2».name;\n}\n",
            ),
            (
                "function f(a) {\n  if (a) use(«a.b.c»);\n  else done();\n}\n",
                "function f(a) {\n  if (a) {\n    const «c» = a.b.c;\n    use(«c»);\n  }\n  else done();\n}\n",
            ),
            (
                "class A {\n  size = «this.items.length» + 1;\n}\n",
                "!There is no statement here",
            ),
            (
                "function f(a) {\n  «a.run»(1);\n}\n",
                "!`a.run` is what is called here",
            ),
        ],
    );
}

#[test]
fn in_c_and_cpp() {
    extracted(
        "c",
        &[
            (
                "struct item { int price; };\n\nint f(struct item *item) {\n    return «item->price * 2» + 1;\n}\n",
                "struct item { int price; };\n\nint f(struct item *item) {\n    int «product» = item->price * 2;\n    return «product» + 1;\n}\n",
            ),
            // This one is indented by tabs, whatever the settings say.
            (
                "void f(int id) {\n\tstart();\n\tif (id)\n\t\tputs(id, «id + 1»);\n}\n",
                "void f(int id) {\n\tstart();\n\tif (id) {\n\t\tint «sum» = id + 1;\n\t\tputs(id, «sum»);\n\t}\n}\n",
            ),
            (
                "const char *name_of(int id);\n\nvoid f(int id) {\n    if (id) puts(«name_of(id)»);\n}\n",
                "const char *name_of(int id);\n\nvoid f(int id) {\n    if (id) {\n        const char *«name_of2» = name_of(id);\n        puts(«name_of2»);\n    }\n}\n",
            ),
            (
                "void f(void *p) {\n    use(«p + 1», sizeof(p));\n}\n",
                "void f(void *p) {\n    __auto_type «sum» = p + 1;\n    use(«sum», sizeof(p));\n}\n",
            ),
            (
                "void f(struct order *order) {\n    «order->buyer»->age = 1;\n}\n",
                "void f(struct order *order) {\n    __auto_type «buyer» = order->buyer;\n    «buyer»->age = 1;\n}\n",
            ),
            (
                "void f(struct order *order) {\n    «order->buyer».age = 1;\n}\n",
                "!`order->buyer` is changed on line 2, and a variable could be a copy of it",
            ),
            (
                "void f(char *p) {\n    use(sizeof(«p[0]»));\n}\n",
                "!is not an expression with a value here",
            ),
            (
                "void f(int a) {\n    int b[«a + 1»];\n}\n",
                "!is not an expression with a value here",
            ),
        ],
    );
    extracted(
        "cpp",
        &[
            // `lift` may want the thing itself.
            (
                "void f(Box &box) {\n    lift(«box.value»);\n}\n",
                "void f(Box &box) {\n    auto &«value» = box.value;\n    lift(«value»);\n}\n",
            ),
            (
                "void f(std::vector<int> &xs) {\n    «xs.push_back(1)»;\n}\n",
                "!`xs.push_back(1)` gives nothing back",
            ),
            (
                "int f(Order &order) {\n    return «order.items».size();\n}\n",
                "int f(Order &order) {\n    auto &«items» = order.items;\n    return «items».size();\n}\n",
            ),
            (
                "int f(int a, int b) {\n    return («a + b») * 2;\n}\n",
                "int f(int a, int b) {\n    auto «sum» = a + b;\n    return «sum» * 2;\n}\n",
            ),
        ],
    );
}

#[test]
fn a_long_function_is_read_once() {
    const LINES: usize = 20_000;
    let (text, selections) = unmarked(&format!(
        "package a\n\nfunc f(a, b int) {{\n\tconsume(«a + b»)\n{}}}\n",
        "\tconsume(a + b)\n".repeat(LINES - 1)
    ));
    let selection = selections.first().cloned().expect("a mark in the text");
    let started = std::time::Instant::now();
    let rewrite = worked_out(
        Refactoring::ExtractVariable,
        "go",
        text,
        "\t".to_string(),
        selection,
        0,
    )
    .expect("the variable is extracted");
    assert_eq!(rewrite.edits.len(), LINES + 1);
    // Reading it again for every place takes many minutes.
    assert!(started.elapsed() < std::time::Duration::from_secs(60));
}
