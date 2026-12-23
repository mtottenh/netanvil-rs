// Example Rhai request generator for netanvil-rs.
//
// Usage:
//   netanvil-cli test --url http://localhost:8080 --plugin generator.rhai
//
// `targets` (the URLs) and `counter` (0 at first) exist from the start. The script
// can declare further variables outside of functions. `generate` can use and change
// them all; functions that it calls get what they need as arguments.

// Called per-request on the hot path.
// ctx fields: request_id, core_id, is_sampled, session_id
// Must return: #{ method, url, headers, body }
fn generate(ctx) {
    let idx = counter % targets.len();
    let url = targets[idx] + "?seq=" + counter + "&core=" + ctx.core_id;

    let body = `{"request_id":` + ctx.request_id
             + `,"seq":` + counter
             + `,"core_id":` + ctx.core_id + "}";

    counter += 1;

    #{
        method: "GET",
        url: url,
        headers: [
            ["Content-Type", "application/json"],
            ["X-Request-ID", "" + ctx.request_id]
        ],
        body: body
    }
}
