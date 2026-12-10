// Fixture: unwrap-or-default-on-fallible
// `// ruleid:` lines must match and `// ok:` lines must not (checked by
// rust_silent_failure_rules_match_exactly_their_annotated_lines).
use std::fs;

impl Model {
    fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default() // ruleid: unwrap-or-default-on-fallible
    }
}

fn save(store: &Store, items: &[Item]) -> String {
    let body = serde_json::to_string(items).unwrap_or_default(); // ruleid: unwrap-or-default-on-fallible
    let v = serde_json::to_value(items).unwrap_or_else(|_| serde_json::Value::Null); // ruleid: unwrap-or-default-on-fallible
    let cfg = toml::from_str::<Config>(&body).unwrap_or_else(|_| Config::default()); // ruleid: unwrap-or-default-on-fallible
    let feedback = store.load_all().unwrap_or_default(); // ruleid: unwrap-or-default-on-fallible
    let cache = crate::judge::load_cache(path).unwrap_or_default(); // ruleid: unwrap-or-default-on-fallible
    let n = fs::read_to_string("n").unwrap_or_else(|_| String::new()); // ruleid: unwrap-or-default-on-fallible
    let bytes = serde_json::to_vec(items).ok().unwrap_or(fallback); // ruleid: unwrap-or-default-on-fallible
    String::new()
}

async fn http(resp: Response) {
    let message = resp.text().await.unwrap_or_default(); // ruleid: unwrap-or-default-on-fallible
    let body = self.block_on(resp.text()).unwrap_or_default(); // ruleid: unwrap-or-default-on-fallible
    let body = futures::executor::block_on(resp.text()).unwrap_or_default(); // ruleid: unwrap-or-default-on-fallible
}

fn blocking(resp: reqwest::blocking::Response) {
    let message = resp.text().unwrap_or_default(); // ruleid: unwrap-or-default-on-fallible
    let page = resp.json::<Page>().unwrap_or_default(); // ruleid: unwrap-or-default-on-fallible
}

async fn typed_json(resp: Response) {
    let page = resp.json::<Page>().await.unwrap_or_default(); // ruleid: unwrap-or-default-on-fallible
}

fn benign(opts: Opts, map: &HashMap<String, Meta>) {
    // Option defaults: there is no error to lose.
    let meta = map.get("k").cloned().unwrap_or_default(); // ok: unwrap-or-default-on-fallible
    let name = opts.name.unwrap_or_default(); // ok: unwrap-or-default-on-fallible
    let ts = v["ts"].as_str().unwrap_or_default(); // ok: unwrap-or-default-on-fallible
    // An unset environment variable meaning "empty" is the documented default.
    let hosts = std::env::var("HOSTS").unwrap_or_default(); // ok: unwrap-or-default-on-fallible
    // Canonicalisation falling back to the path as given.
    let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone()); // ok: unwrap-or-default-on-fallible
    // Already reported by silent-error-conversion; not reported twice.
    let raw = fs::read_to_string("c").unwrap_or_default(); // ok: unwrap-or-default-on-fallible
    let parsed = serde_json::from_str::<V>(&raw).unwrap_or_default(); // ok: unwrap-or-default-on-fallible
    let list = std::fs::read_dir(".").ok().unwrap_or(empty()); // ok: unwrap-or-default-on-fallible
    // Error is handled.
    let s = serde_json::to_string(&opts)?; // ok: unwrap-or-default-on-fallible
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        let s = serde_json::to_string(&x).unwrap_or_default(); // ok: unwrap-or-default-on-fallible
    }
}
