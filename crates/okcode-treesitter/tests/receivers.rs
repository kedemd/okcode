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
