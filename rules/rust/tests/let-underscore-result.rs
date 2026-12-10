// Fixture: let-underscore-result
// Every `ruleid` line must match and no `ok` line may (checked by
// rust_silent_failure_rules_match_exactly_their_annotated_lines).
use std::fs;
use std::io::{self, Write};

fn save(path: &Path, model: &Model) {
    let _ = fs::write(path, model.to_toml()); // ruleid: let-underscore-result
    let _ = std::fs::create_dir_all(parent); // ruleid: let-underscore-result
    let _ = fs::rename(&tmp, path); // ruleid: let-underscore-result
    let _ = store.save(&entries); // ruleid: let-underscore-result
    let _ = writer.flush(); // ruleid: let-underscore-result
    let _ = serde_json::to_writer(&mut file, &model); // ruleid: let-underscore-result
}

async fn save_async(path: &Path, body: String) {
    let _ = tokio::fs::write(path, body).await; // ruleid: let-underscore-result
    let _ = tx.send(Event::Saved).await; // ok: let-underscore-result
    // An HTTP request's `send()` takes no value; its Result is the response.
    let _ = client.post(url).json(&body).send().await; // ruleid: let-underscore-result
    // A socket send borrows its buffer; a channel send moves the value.
    let _ = socket.send(&buf); // ruleid: let-underscore-result
    let _ = udp.send(&packet[..n]).await; // ruleid: let-underscore-result
}

fn not_results(a: &mut Vec<u8>, b: &mut Vec<u8>) {
    // std::mem path forms return the old value or (), not a Result.
    let _ = std::mem::replace(a, Vec::new()); // ok: let-underscore-result
    let _ = mem::take(a); // ok: let-underscore-result
    let _ = std::mem::swap(a, b); // ok: let-underscore-result
    // Already reported by silent-error-conversion; not reported twice.
    let _ = fs::read_to_string("cfg").ok(); // ok: let-underscore-result
    let _ = serde_json::from_str::<V>(s).unwrap_or_default(); // ok: let-underscore-result
}

fn best_effort(tx: Sender<Event>, lock_file: File) {
    // Progress output: a failed flush of stderr has nobody to tell.
    let _ = io::stderr().flush(); // ok: let-underscore-result
    let _ = std::io::stdout().flush(); // ok: let-underscore-result
    let _ = stderr().flush(); // ok: let-underscore-result
    // Not the process's own stdio: a child's pipe or a custom writer.
    let _ = child_stdout().flush(); // ruleid: let-underscore-result
    let _ = self.my_stderr().flush(); // ruleid: let-underscore-result
    // Cleanup of a temporary or sidecar file.
    let _ = std::fs::remove_file(&tmp); // ok: let-underscore-result
    let _ = fs::remove_dir_all(&scratch); // ok: let-underscore-result
    // Watcher channel: the receiver may legitimately be gone (#737).
    let _ = tx.send(Event::Changed); // ok: let-underscore-result
    let _ = tx_clone.try_send(Event::Changed); // ok: let-underscore-result
    // Lock release; dropping the file releases it anyway.
    let _ = lock_file.unlock(); // ok: let-underscore-result
    let _ = fs2::FileExt::unlock(&sidecar); // ok: let-underscore-result
    // Collection methods return Option or the old value, not an error.
    let _ = map.insert(k, v); // ok: let-underscore-result
    let _ = set.remove(&k); // ok: let-underscore-result
    // Named binding or handled.
    let _guard = fs::write(path, "x"); // ok: let-underscore-result
    fs::write(path, "x")?; // ok: let-underscore-result
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        let _ = std::fs::write(dir.join("a"), "x"); // ok: let-underscore-result
    }
}
