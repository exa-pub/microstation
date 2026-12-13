//! The fake login page: what the user's phone opens after scanning the QR code
//! (`<website>/loginDeepControl?challenge=...&uuid=...`). It shows the verification code of
//! the login and an approve button, which does the same as the control API's approval.

use bytes::Bytes;
use http::{Method, Response};

use crate::auth::{LoginSelector, LoginState};
use crate::http::{html_response, parse_query, Body, Ctx};

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn page(title: &str, body: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} · fakegrok</title>
<style>
body {{ font: 16px/1.5 system-ui, sans-serif; max-width: 30rem; margin: 2rem auto; padding: 0 1rem; color: #1c1c1c; background: #f6f6f4; }}
h1 {{ font-size: 1.3rem; }}
.code {{ font: 700 2.2rem/1.2 ui-monospace, monospace; letter-spacing: .12em; padding: .8rem 1rem; background: #fff; border: 1px solid #d0d0cc; border-radius: .5rem; text-align: center; }}
button {{ font: inherit; padding: .6rem 1.2rem; border-radius: .4rem; border: 1px solid #1c1c1c; cursor: pointer; }}
button.primary {{ background: #1c1c1c; color: #fff; }}
form {{ display: inline; }}
.note {{ color: #666; font-size: .85rem; }}
.banner {{ background: #fff3cd; border: 1px solid #e0c97a; padding: .4rem .7rem; border-radius: .4rem; font-size: .85rem; }}
</style></head><body>
<p class="banner">fakegrok: a test stand-in for the Grok Bot sign-in page. Nothing here reaches a real account.</p>
{body}
</body></html>"#
    )
}

/// `GET /`: the pending logins.
pub fn index(ctx: &Ctx) -> Response<Body> {
    let st = ctx.inner.st();
    let mut items = String::new();
    for login in st.auth.logins.values().filter(|l| l.state == LoginState::Pending) {
        let challenge = login.challenge.clone().unwrap_or_default();
        items.push_str(&format!(
            "<li><a href=\"/loginDeepControl?challenge={}&uuid={}\">{} — {}</a></li>",
            escape(&challenge),
            escape(&login.uuid),
            escape(if login.short_code.is_empty() { "(no code)" } else { &login.short_code }),
            escape(if login.device_name.is_empty() { "unnamed device" } else { &login.device_name }),
        ));
    }
    if items.is_empty() {
        items = "<li>none</li>".into();
    }
    html_response(200, page("Pending sign-ins", &format!("<h1>Pending sign-ins</h1><ul>{items}</ul>")))
}

/// `GET /loginDeepControl?challenge=...&uuid=...`.
pub fn login_page(ctx: &Ctx) -> Response<Body> {
    let (Some(uuid), Some(challenge)) = (ctx.query_param("uuid"), ctx.query_param("challenge")) else {
        return html_response(400, page("Sign in", "<h1>This sign-in link is incomplete</h1><p>It needs <code>uuid</code> and <code>challenge</code>.</p>"));
    };
    for (key, want) in [("mode", "login"), ("redirectTarget", "sand")] {
        if ctx.query_param(key).as_deref() != Some(want) {
            ctx.violation("login-url/query", format!("login URL without {key}={want}"));
        }
    }
    let now = ctx.inner.now_ms();
    // A login without an intent (legacy flow) becomes known to the server here.
    let login = ctx.inner.st().auth.open_page(&uuid, &challenge, now);
    if login.challenge.as_deref() != Some(challenge.as_str()) {
        ctx.violation("login-url/challenge", "the challenge in the login URL differs from the one of the login intent");
    }
    ctx.inner.bump();
    let code = if login.short_code.is_empty() {
        "<p class=\"note\">This sign-in has no verification code (legacy flow without a login intent).</p>".to_owned()
    } else {
        format!("<p>Check that your device shows this code:</p><p class=\"code\">{}</p>", escape(&login.short_code))
    };
    let device = if login.device_name.is_empty() { "a device".to_owned() } else { format!("<b>{}</b>", escape(&login.device_name)) };
    let body = match login.state {
        LoginState::Pending => format!(
            r#"<h1>Sign in {device} to Grok Bot?</h1>{code}
<p>
<form method="post" action="/loginDeepControl/approve"><input type="hidden" name="uuid" value="{uuid}"><button class="primary" id="approve">Approve</button></form>
<form method="post" action="/loginDeepControl/deny"><input type="hidden" name="uuid" value="{uuid}"><button id="deny">Deny (device policy)</button></form>
</p>"#,
            uuid = escape(&uuid)
        ),
        LoginState::Approved | LoginState::Completed => format!("<h1>Signed in</h1>{code}<p>You can return to the device.</p>"),
        LoginState::Denied => "<h1>Sign-in refused</h1><p>Sign-in on this device is restricted by the organisation's device policy.</p>".to_owned(),
    };
    html_response(200, page("Sign in", &body))
}

/// `POST /loginDeepControl/approve|deny` with a form body `uuid=...`.
pub fn decide(ctx: &Ctx, body: &Bytes, approve: bool) -> Response<Body> {
    if ctx.method != Method::POST {
        return html_response(405, page("Sign in", "<h1>Use the button</h1>"));
    }
    let form = parse_query(&String::from_utf8_lossy(body));
    let uuid = form.into_iter().find(|(k, _)| k == "uuid").map(|(_, v)| v).unwrap_or_default();
    let hit = ctx.inner.st().auth.decide(&LoginSelector { uuid: Some(uuid), ..Default::default() }, approve);
    ctx.inner.bump();
    let text = match (hit.is_empty(), approve) {
        (true, _) => "<h1>Nothing to do</h1><p>This sign-in is not pending (any more).</p>",
        (false, true) => "<h1>Signed in</h1><p>You can return to the device.</p>",
        (false, false) => "<h1>Sign-in refused</h1><p>The device will report a policy restriction.</p>",
    };
    html_response(200, page("Sign in", text))
}
