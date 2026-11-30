// 后端接口调用
// 由 web/index.html 拆分而来；经典脚本，按 index.html 中的顺序加载，共享全局作用域。
'use strict';

// ---------------- API ----------------
// 令牌放在请求头里；WebSocket 和 <img> / <a> 下载链接带不了请求头，它们继续用 withToken
const withToken = (url) => {
  const tk = pref.get('token', '');
  return tk ? url + (url.includes('?') ? '&' : '?') + 'token=' + encodeURIComponent(tk) : url;
};
const tokenHeader = () => { const tk = pref.get('token', ''); return tk ? { 'x-token': tk } : {}; };
let tokenAsk = null;
async function api(path, opts = {}) {
  const r = await fetch(path, { ...opts, headers: { 'content-type': 'application/json', 'x-lang': LANG, ...tokenHeader(), ...(opts.headers || {}) } });
  let body = null;
  try { body = await r.json(); } catch {}
  if (r.status === 401 && !/[?&]peer=(?!local(&|$))[^&]/.test(path)) {
    // 从其他设备的浏览器访问：请求这台电脑授权（旧版本或固定令牌：直接输入令牌）
    // 发往远程电脑的请求（?peer=）被拒绝是对方没授权本机，不是本机要令牌，不在这里弹框
    let desc = null;
    // 令牌被撤销或不对：先清掉它，再请用户重新请求
    if (body && body.code === 'token_invalid' && pref.get('token')) {
      pref.set('token', '');
      desc = t('授权已失效，请重新请求');
    }
    tokenAsk = tokenAsk || (body && body.pair ? browserPairDialog(desc)
      : promptDialog(t('需要访问令牌'), t('这台 DroidBridge 启用了访问令牌。'), { type: 'password', value: pref.get('token', '') }))
      .finally(() => { tokenAsk = null; });
    const tk = await tokenAsk;
    if (tk) { pref.set('token', tk.trim()); return api(path, opts); }
  }
  if (!r.ok) {
    const e = new Error((body && body.error) || ('HTTP ' + r.status));
    e.status = r.status; e.body = body;
    throw e;
  }
  return body;
}
