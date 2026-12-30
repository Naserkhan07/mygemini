# mygemini

Your own Gemini login as an API in the format of OpenAI: `/v1/chat/completions` and `/v1/models`.

| Setting | What it is |
| :--- | :--- |
| `API_KEY` | Needed. A key you make up; everybody who uses the server has to send it |
| `COOKIE_HEADER` | Optional. A Gemini login to begin with |
| `PORT`, `HOST` | Optional. `8000` and `0.0.0.0` |

## Keeping the login fresh

Google ends the login of the server again and again. Your computer can send a new one by itself:

```
cargo run --release -- cookies setup
```

It asks for the address of your server and its `API_KEY`, and opens a browser window of its own. Sign in to
Gemini there, best with a **spare** Google account, and close the window. From then on your computer asks
the server every 30 minutes whether its login still works, and sends a new one when it does not. The server
takes it without a restart, and only when Gemini accepts it. Your computer has to be on for that.

| Command | What it does |
| :--- | :--- |
| `cookies now` | Sends the login at once |
| `cookies watch` | Sends it only when it is needed; this is what runs every 30 minutes |
| `cookies stop` | Ends the automatic check |

The program sees no password. It sends only the cookies `__Secure-1PSID` and `__Secure-1PSIDTS`, and only over
https. **Whoever has these two can use the Google account**, so keep `API_KEY` secret. The browser profile and
the address and key of the server are in the folder `.mygemini` in your home folder.

### When the server runs on Render

A restart, or a free server that went to sleep, begins with `COOKIE_HEADER` again. So `cookies setup` can also
save each new login there. It asks for:

- **the service:** the address of its page in the dashboard, or its id `srv-...`
- **a Render API key:** make one under
  [Account Settings, API Keys](https://dashboard.render.com/u/settings#api-keys). It can change everything in
  your Render account. It stays in `.mygemini` on your computer and is sent only to Render.

Render then restarts the server with the new login, without building it again. With only Enter instead of a
service this is left out.
