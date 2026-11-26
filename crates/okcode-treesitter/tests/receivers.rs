//! Call receivers and local bindings, recorded for the caller index.
use okcode_treesitter::extract_for;
use serde_json::Value;

fn refs(id: &str, path: &str, src: &str) -> Vec<Value> {
    extract_for(id, path, src).unwrap()["references"].as_array().unwrap().clone()
}
fn find<'a>(r: &'a [Value], kind: &str, name: &str) -> Vec<&'a Value> {
    r.iter().filter(|x| x["kind"] == kind && x["name"] == name).collect()
}

#[test]
fn typescript() {
    let r = refs("typescript", "a.ts", "class C {\n  m() { this.n(); }\n  n() {}\n}\nfunction f() {\n  const x = new Foo();\n  x.bar();\n  helper();\n  a.b.c();\n}\n");
    assert_eq!(find(&r, "call", "n").len(), 1, "{r:?}");
    assert_eq!(find(&r, "call", "n")[0]["recv"], "this");
    assert_eq!(find(&r, "call", "bar")[0]["recv"], "x");
    assert!(find(&r, "call", "helper")[0].get("recv").is_none());
    assert!(find(&r, "call", "c")[0].get("recv").is_none(), "a.b.c(): no plain receiver");
    assert_eq!(find(&r, "bind", "x")[0]["of"], "Foo");
}

#[test]
fn python() {
    let r = refs("python", "a.py", "import os\nclass C:\n    def m(self):\n        self.n()\n        x = Foo()\n        x.bar()\n        os.path.join('a')\n        force_str(1)\n");
    assert_eq!(find(&r, "call", "n")[0]["recv"], "self", "{r:?}");
    assert_eq!(find(&r, "call", "bar")[0]["recv"], "x");
    assert_eq!(find(&r, "call", "force_str").len(), 1);
    assert_eq!(find(&r, "bind", "x")[0]["of"], "Foo");
}

#[test]
fn go() {
    let r = refs("go", "a.go", "package a\nfunc f() {\n  fmt.Println(1)\n  g()\n}\n");
    assert_eq!(find(&r, "call", "Println")[0]["recv"], "fmt", "{r:?}");
    assert!(find(&r, "call", "g")[0].get("recv").is_none());
}

#[test]
fn tsx_components_are_calls() {
    let r = refs("typescript", "a.tsx", "export function Page() {\n  return <div><TopCities a={1} /><Panel>x</Panel></div>;\n}\n");
    assert_eq!(find(&r, "call", "TopCities").len(), 1, "{r:?}");
    assert_eq!(find(&r, "call", "Panel").len(), 1);
    assert!(find(&r, "call", "div").is_empty());
}

fn supers(r: &[Value], of: &str) -> Vec<String> {
    let mut v: Vec<String> = r.iter().filter(|x| x["kind"] == "extends" && x["of"] == of).map(|x| x["name"].as_str().unwrap().to_string()).collect();
    v.sort();
    v
}

#[test]
fn extends_per_language() {
    let r = refs("typescript", "a.ts", "class A extends B implements I, J<number> {}\nabstract class Z extends B {}\ninterface I extends K, L<string> {}\n");
    assert_eq!(supers(&r, "A"), ["B", "I", "J"], "{r:?}");
    assert_eq!(supers(&r, "Z"), ["B"]);
    assert_eq!(supers(&r, "I"), ["K", "L"]);
    let r = refs("typescript", "a.tsx", "class A extends B implements I {}\n");
    assert_eq!(supers(&r, "A"), ["B", "I"], "{r:?}");
    let r = refs("python", "a.py", "class A(Base, mod.Mixin, metaclass=M):\n    pass\n");
    assert_eq!(supers(&r, "A"), ["Base", "Mixin"], "{r:?}");
    assert_eq!(find(&r, "extends", "Mixin")[0]["recv"], "mod");
    let r = refs("java", "A.java", "class A extends B<T> implements I, J<X> {}\ninterface I extends K {}\n");
    assert_eq!(supers(&r, "A"), ["B", "I", "J"], "{r:?}");
    assert_eq!(supers(&r, "I"), ["K"]);
    let r = refs("csharp", "A.cs", "class A : B, IThing<int> {}\ninterface IThing<T> : IBase {}\nstruct S : IBase {}\n");
    assert_eq!(supers(&r, "A"), ["B", "IThing"], "{r:?}");
    assert_eq!(supers(&r, "IThing"), ["IBase"]);
    assert_eq!(supers(&r, "S"), ["IBase"]);
    let r = refs("php", "a.php", "<?php\nclass A extends B implements I, \\Ns\\J {}\ninterface I extends K {}\n");
    assert_eq!(supers(&r, "A"), ["B", "I", "J"], "{r:?}");
    assert_eq!(supers(&r, "I"), ["K"]);
}
