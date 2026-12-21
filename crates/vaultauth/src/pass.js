// Opens a guest pass link, /pass#<id>.<secret>: the secret sits in the
// fragment, which browsers never send, so it stays out of server and proxy
// logs. Take it out of the address bar and history first, then POST it to
// /pass, which sets the guest cookie and sends the browser to /.
const [id = "", secret = ""] = location.hash.slice(1).split(".", 2);
history.replaceState(null, "", location.pathname);
const form = document.createElement("form");
form.method = "post";
form.action = "/pass";
for (const [name, value] of Object.entries({ id, secret })) {
  const input = document.createElement("input");
  input.type = "hidden";
  input.name = name;
  input.value = value;
  form.append(input);
}
document.body.append(form);
form.submit();
