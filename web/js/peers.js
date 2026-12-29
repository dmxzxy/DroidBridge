// 远程电脑：菜单、添加/编辑、无线连接、设置、帮助
// 由 web/index.html 拆分而来；经典脚本，按 index.html 中的顺序加载，共享全局作用域。
'use strict';

function hostMenu(anchor, r) { menu(anchor, hostItems(r).filter(Boolean)); }
function hostItems(r) {
  return [
    ...(needsUpdate(r) ? [{ icon: 'download', label: t('更新到 {0}', INFO.version), fn: () => updatePeer(r) }, '-'] : []),
    { icon: 'wifi', label: t('无线连接设备…'), fn: () => wirelessDialog(r) },
    { icon: 'refresh', label: t('刷新'), fn: async () => { await refreshHost(r); renderSide(); if (r.error) toast(r.error, { kind: 'bad', ms: 4000 }); } },
    { icon: 'edit', label: t('编辑'), fn: () => peerDialog(r) },
    r.error || (ME && !ME.manage) ? null : { icon: 'lock', label: t('访问设置…'), fn: () => clientsDialog(r) },
    { icon: 'download', label: t('通过 SSH 重新安装…'), fn: () => peerDialog(r, { install: true }) },
    { icon: 'copy', label: t('复制地址'), fn: () => copyText(r.link && r.link.address ? r.link.address : r.addr) },
    // 跨网络连接的进程意外退出：重新建立
    r.link && r.link.state === 'failed' ? { icon: 'refresh', label: t('重新连接'), fn: () => retryLink(r) } : null,
    '-',
    { icon: 'trash', label: t('移除'), danger: true, fn: () => removePeer(r) },
  ];
}

// 添加 / 编辑远程电脑。opts.install=true：直接进入“通过 SSH 安装”
function peerDialog(p, opts = {}) {
  const editing = !!p && !opts.install && !p.prefill;
  const saved = p && p.ssh ? { auth: p.ssh.auth, user: p.ssh.user || '', key: p.ssh.key_file || '' } : {};
  const sshPref = (k, d) => saved[k] !== undefined && saved[k] !== '' ? saved[k] : pref.get('ssh_' + k, d);
  let mode = opts.install ? 'ssh' : 'run';
  let authMode = sshPref('auth', 'agent');

  // ---- 输入框 ----
  const addr = h('input', { class: 'input', value: p ? p.addr : '', autofocus: true, required: true, autocomplete: 'off', spellcheck: 'false' });
  // 跨网络地址（实验性）：对方在设置里打开“跨网络连接”后显示的地址
  const linkAddr = h('textarea', { class: 'input', rows: 3, autocomplete: 'off', spellcheck: 'false', placeholder: 'tc…',
    style: 'height:auto;padding:8px 10px;font:12px Consolas,"SF Mono",monospace;resize:vertical' });
  if (p && p.link) linkAddr.value = p.link.address || '';
  const name = h('input', { class: 'input', value: p && p.name ? p.name : '', placeholder: t('默认使用对方的计算机名'), autocomplete: 'off' });
  const token = h('input', { class: 'input', type: 'password', autocomplete: 'new-password' });
  const user = h('input', { class: 'input', value: sshPref('user', ''), autocomplete: 'off', spellcheck: 'false' });
  const password = h('input', { class: 'input', type: 'password', autocomplete: 'new-password' });
  const remember = h('input', { type: 'checkbox' }); remember.checked = sshPref('remember', '1') === '1';
  const keyList = h('datalist', { id: 'sshkeys' });
  const keyFile = h('input', { class: 'input', list: 'sshkeys', value: sshPref('key', ''), placeholder: '~/.ssh/id_ed25519', autocomplete: 'off', spellcheck: 'false' });
  const passphrase = h('input', { class: 'input', type: 'password', placeholder: t('密钥没有口令可不填'), autocomplete: 'new-password' });
  const sshPort = h('input', { class: 'input', placeholder: '22', inputmode: 'numeric', autocomplete: 'off', value: p && p.ssh && p.ssh.port ? String(p.ssh.port) : '' });
  api('/api/ssh/keys').then(r => {
    keyList.replaceChildren(...(r.keys || []).map(k => h('option', { value: k })));
    if (!keyFile.value && r.keys && r.keys.length) keyFile.value = r.keys[0];
  }).catch(() => {});

  const err = h('div', { class: 'dlg-err' }, editing && p.error ? p.error : '');
  const ok = h('button', { class: 'btn primary', type: 'submit' });
  const cancel = h('button', { class: 'btn', type: 'button', onclick: () => dlg.close() }, t('取消'));
  const intro = h('div', { class: 'intro' });

  // ---- “已运行”模式：地址、名称；访问令牌默认收起 ----
  const addrHint = h('div', { class: 'hint' });
  const addrField = h('div', { class: 'field' }, h('label', {}, t('地址')), addr, addrHint);
  const linkField = h('div', { class: 'field' }, h('label', {}, t('跨网络地址（实验性）')), linkAddr,
    h('div', { class: 'hint' }, t('对方在“设置 → 连接 → 跨网络连接（实验性）”里开启后显示的连接码。粘贴到这里即可通过中继连接对方，无需在同一网络。')));
  const nameSlot = h('div'), tokenSlot = h('div');
  const nameField = field(t('名称'), nameSlot);
  const tokenField = field(t('访问令牌'), tokenSlot, t('对方启动时用 --token 设置的令牌'));
  const tokenLink = h('button', { class: 'linkbtn', type: 'button', onclick: () => { tokenLink.hidden = true; tokenField.hidden = false; token.focus(); } }, t('对方设置了访问令牌？'));
  const showToken = editing ? p.has_token : !!(p && p.auth);
  tokenField.hidden = !(editing || showToken);
  tokenLink.hidden = editing || showToken;
  const runBox = h('div', { class: 'grid-b' }, nameField, h('div', {}, tokenLink), tokenField);

  // ---- 局域网发现：只在“已运行”模式下添加时显示，点一下就能添加 ----
  const foundList = h('div', { class: 'pf-list' });
  const foundState = h('span', { class: 'pf-state' });
  const foundBox = h('div', { class: 'pf' }, h('div', { class: 'pf-h' }, h('span', {}, t('在局域网中发现')), foundState), foundList);
  const manualTitle = h('div', { class: 'pf-or' }, t('或手动输入地址'));
  let foundEnabled = true, searchedAt = Date.now(), adding = null;
  function renderFound() {
    foundState.replaceChildren(foundEnabled && FOUND.length ? '' : foundEnabled ? h('span', { class: 'spin sm' }) : '');
    if (!foundEnabled) { foundList.replaceChildren(h('div', { class: 'pf-empty' }, t('本机未开启局域网发现，请手动输入地址'))); return; }
    if (!FOUND.length) {
      foundList.replaceChildren(h('div', { class: 'pf-empty' }, Date.now() - searchedAt < 6000
        ? t('正在搜索局域网内运行 DroidBridge 的电脑…')
        : t('暂未发现其他电脑。对方需要运行 DroidBridge 并在同一网络，也可以在下面手动输入地址。')));
      return;
    }
    foundList.replaceChildren(...FOUND.map(f => {
      const busy = adding === f.addr;
      return ctxMenu(h('div', { class: 'found', title: f.addr, onclick: () => pickFound(f) },
        h('span', { class: 'hn' }, f.name), h('span', { class: 'meta' }, f.addr),
        f.auth && !f.pairing ? h('span', { class: 'lock', title: t('需要访问令牌') }, t('需令牌')) : null,
        busy ? h('span', { class: 'spin sm' }) : h('button', { class: 'btn sm', type: 'button', onclick: e => { e.stopPropagation(); pickFound(f); } }, t('添加'))), () => [
        { icon: 'plus', label: t('添加'), fn: () => pickFound(f) },
        { icon: 'copy', label: t('复制地址'), fn: () => copyText(f.addr) },
      ]);
    }));
  }
  async function pickFound(f) {
    if (adding) return;
    err.textContent = '';
    // 旧版本且设置了访问令牌：填好地址，等用户输入令牌（新版本走授权请求）
    if (f.auth && !f.pairing) { addr.value = f.addr; name.value = name.value || f.name; tokenLink.hidden = true; tokenField.hidden = false; token.focus(); return; }
    adding = f.addr; renderFound();
    try {
      const res = await api('/api/peers', { method: 'POST', body: JSON.stringify({ addr: f.addr, name: '' }) });
      dlg.close();
      toast(t('已添加 ') + res.name, { kind: 'ok' });
      refreshAll();
    } catch (e) {
      if (e.body && (e.body.need_pair || e.body.code === 'need_pair')) { dlg.close(); requestPeerAuth({ addr: f.addr, name: f.name }); }
      else err.textContent = e.message;
    }
    adding = null; if (dlg.open) renderFound();
  }
  // 打开后先等一下再刷新一次：刚向局域网问过谁在线，关机的电脑这时才会从列表里消失
  async function pollFound() {
    let sig = '';
    for (let wait = 1200; dlg.open; wait = 2000) {
      try { const r = await api('/api/discovered?fresh=1'); FOUND = r.list || []; foundEnabled = r.enabled !== false; } catch {}
      if (!dlg.open) break;
      // 列表没变就不重画
      const now = JSON.stringify([foundEnabled, FOUND]);
      if (now !== sig) { sig = now; renderFound(); renderSideFoot(); }
      await new Promise(r => setTimeout(r, wait));
    }
  }

  // ---- “SSH 安装”模式 ----
  const AUTHS = [['agent', t('本机密钥')], ['password', t('密码')], ['key', t('密钥文件')]];
  const authBtns = {};
  const authSeg = h('div', { class: 'seg sm' }, AUTHS.map(([k, l]) => (authBtns[k] = h('button', { type: 'button', onclick: () => setAuth(k) }, l))));
  const authHint = h('div', { class: 'hint' });
  const pwField = field(t('密码'), password, t('只用于这次安装，不会保存'));
  const rememberRow = h('label', { class: 'check' }, remember, h('span', {}, t('记住登录：把本机公钥加到对方，以后不用再输密码')));
  const keyField = field(t('密钥文件'), h('div', {}, keyFile, keyList), t('这台电脑上的私钥路径'));
  const ppField = field(t('密钥口令'), passphrase);
  const advName = h('div'), advToken = h('div');
  const adv = h('details', { class: 'adv' }, h('summary', {}, t('高级选项')),
    h('div', { class: 'grid-b' }, field(t('SSH 端口'), sshPort), field(t('显示名称'), advName),
      field(t('为对方设置访问令牌（可选）'), advToken, t('设置后，其他电脑和浏览器访问它都需要这个令牌'))));
  const sshBox = h('div', { class: 'grid-b' },
    h('div', { class: 'field' }, h('label', {}, t('登录方式')), authSeg, authHint),
    field(t('用户名'), user), pwField, rememberRow, keyField, ppField, adv);

  const tabs = {};
  const seg = h('div', { class: 'seg' }, [['run', t('已运行 DroidBridge')], ['link', t('跨网络地址')], ['ssh', t('通过 SSH 安装')]]
    .map(([k, l]) => (tabs[k] = h('button', { type: 'button', onclick: () => setMode(k) }, l))));
  const viaLink = !!(p && p.link);
  const dlg = dialog({
    title: editing ? t('编辑远程电脑') : opts.install ? t('通过 SSH 重新安装') : t('添加远程电脑'),
    body: editing ? [viaLink ? linkField : addrField, runBox, err] : [seg, intro, foundBox, manualTitle, addrField, linkField, runBox, sshBox, err],
    actions: [cancel, ok], onsubmit: submit,
  });
  dlg.classList.add('wide');
  if (viaLink) addr.required = false;

  function setMode(m) {
    mode = m; err.textContent = '';
    for (const k in tabs) tabs[k].classList.toggle('on', k === m);
    const ssh = m === 'ssh', link = m === 'link';
    runBox.hidden = ssh; sshBox.hidden = !ssh;
    foundBox.hidden = ssh || link; manualTitle.hidden = ssh || link;
    addrField.hidden = link; linkField.hidden = !link; addr.required = !link;
    intro.textContent = ssh
      ? t('用 SSH 登录一台 macOS 或 Linux 电脑，自动安装 DroidBridge 并设为开机启动，然后添加到列表。Windows 电脑请在对方直接运行安装包。')
      : link ? t('对方电脑需要已运行 DroidBridge。连接经 Tailscale 的公共中继（海外）转发，可能较慢。')
      : t('对方电脑已经运行着 DroidBridge（桌面版或服务版），并与本机在同一局域网。');
    if (link) { nameSlot.append(name); tokenSlot.append(token); }
    addr.placeholder = ssh ? t('IP 或主机名，如 192.168.1.20') : '192.168.1.20';
    addrHint.textContent = ssh ? '' : t('端口默认 8730，可写成 IP:端口');
    // 名称、令牌输入框在两种模式间共用
    (ssh ? advName : nameSlot).append(name);
    (ssh ? advToken : tokenSlot).append(token);
    token.placeholder = ssh ? t('留空表示不设置') : '';
    ok.textContent = ssh ? t('安装并添加') : t('添加');
    if (ssh) setAuth(authMode);
  }
  function setAuth(a) {
    authMode = a;
    for (const k in authBtns) authBtns[k].classList.toggle('on', k === a);
    pwField.hidden = a !== 'password'; rememberRow.hidden = a !== 'password';
    keyField.hidden = a !== 'key'; ppField.hidden = a !== 'key';
    user.placeholder = a === 'agent' ? t('留空则使用 ~/.ssh/config 或当前用户名') : t('对方电脑的登录用户名');
    authHint.textContent = {
      agent: t('使用这台电脑 ~/.ssh 里的密钥、ssh-agent 和 ~/.ssh/config，和在命令行执行 ssh 一样。'),
      password: t('用对方电脑的账号密码登录。macOS 需在“系统设置 → 通用 → 共享”中打开“远程登录”。'),
      key: t('使用指定的私钥文件登录。'),
    }[a];
  }

  async function submit() {
    err.textContent = '';
    if (mode === 'ssh' && !editing) return runInstall();
    const useLink = editing ? viaLink : mode === 'link';
    if (useLink && !linkAddr.value.trim()) { err.textContent = t('请粘贴对方的跨网络地址'); linkAddr.focus(); return; }
    ok.disabled = true; const label = ok.textContent; ok.textContent = useLink ? t('正在连接…') : label;
    try {
      const res = await api(editing ? '/api/peers/' + encodeURIComponent(p.id) : '/api/peers', {
        method: editing ? 'PUT' : 'POST',
        body: JSON.stringify(useLink ? { link: linkAddr.value.trim(), name: name.value, token: token.value } : { addr: addr.value, name: name.value, token: token.value }),
      });
      dlg.close();
      toast((editing ? t('已保存 ') : t('已添加 ')) + res.name, { kind: 'ok' });
      // 对方需要批准：按现有流程请求授权（地址是本机的转发端口）
      if (useLink && res.need_pair) requestPeerAuth({ addr: res.addr, name: res.name, id: res.id });
      refreshAll();
    } catch (e) {
      ok.disabled = false; ok.textContent = label;
      if (e.body && (e.body.need_pair || e.body.code === 'need_pair')) {
        dlg.close();
        requestPeerAuth({ addr: addr.value, name: name.value, id: editing ? p.id : null });
        return;
      }
      err.replaceChildren(e.message);
      if (/令牌|token/i.test(e.message)) { tokenLink.hidden = true; tokenField.hidden = false; token.focus(); }
      else if (!editing && !useLink && /无法连接|无法访问|拒绝|refused|超时|timed out|cannot (connect|reach)/i.test(e.message)) {
        err.replaceChildren(t('连不上这台电脑上的 DroidBridge，它可能还没安装或没有运行。'), ' ',
          h('button', { class: 'linkbtn', type: 'button', onclick: () => setMode('ssh') }, t('改为通过 SSH 安装')));
      }
    }
  }

  if (editing) {
    ok.textContent = t('保存'); nameSlot.append(name); tokenSlot.append(token); token.placeholder = p.has_token ? t('已设置，留空保持不变') : '';
    addrHint.textContent = viaLink ? t('地址改变后在这里更新') : t('端口默认 8730，可写成 IP:端口');
  } else { setMode(mode); renderFound(); pollFound(); }

  // ---- SSH 安装：表单替换为步骤进度 ----
  async function runInstall() {
    const port = sshPort.value.trim();
    if (port && !/^\d{1,5}$/.test(port)) { err.textContent = t('SSH 端口不正确'); return; }
    if (authMode === 'password' && !password.value) { err.textContent = t('请填写 SSH 密码'); password.focus(); return; }
    pref.set('ssh_auth', authMode); pref.set('ssh_user', user.value.trim()); pref.set('ssh_remember', remember.checked ? '1' : '0');
    if (authMode === 'key') pref.set('ssh_key', keyFile.value.trim());
    ok.disabled = true;
    let job;
    try {
      job = (await api('/api/install', { method: 'POST', body: JSON.stringify({
        addr: addr.value, name: name.value, token: token.value, user: user.value.trim(), ssh_port: port ? +port : null,
        auth: authMode, password: authMode === 'password' ? password.value : authMode === 'key' ? passphrase.value : '',
        key_file: authMode === 'key' ? keyFile.value.trim() : '', remember: authMode === 'password' && remember.checked,
      }) })).job;
    } catch (e) { err.textContent = e.message; ok.disabled = false; return; }
    password.value = ''; passphrase.value = '';
    const target = addr.value.trim();
    const stepsEl = h('div', { class: 'steps2' });
    const lastEl = h('div', { class: 'logline' });
    const logEl = h('pre', { class: 'logbox', hidden: true });
    const logBtn = h('button', { class: 'linkbtn', type: 'button', onclick: () => { logEl.hidden = !logEl.hidden; logBtn.textContent = logEl.hidden ? t('查看日志') : t('收起日志'); logEl.scrollTop = logEl.scrollHeight; } }, t('查看日志'));
    const body = $('.dlg-b', dlg);
    body.replaceChildren(stepsEl, lastEl, h('div', {}, logBtn), logEl, err);
    $('.dlg-h', dlg).textContent = t('正在安装到 ') + target;
    const d = $('.dlg-d', dlg); if (d) d.textContent = t('可以关闭窗口，安装会在后台继续。');
    cancel.textContent = t('后台运行');
    ok.hidden = true;
    let since = 0, lines = [];
    const tt = toast(t('正在安装到 ') + target + '…', { sticky: true });
    while (true) {
      let s;
      try { s = await api(`/api/install/${job}?since=${since}`); } catch (e) { await new Promise(r => setTimeout(r, 1500)); continue; }
      since = s.next;
      if (s.log.length) { lines.push(...s.log); if (lines.length > 500) lines = lines.slice(-500); logEl.textContent = lines.join('\n'); logEl.scrollTop = logEl.scrollHeight; lastEl.textContent = lines[lines.length - 1]; }
      stepsEl.replaceChildren(...s.steps.map((name, i) => {
        const last = i === s.steps.length - 1;
        const icon = !last || s.state === 'done' ? h('span', { class: 'st-ok', html: svg('check') })
          : s.state === 'failed' ? h('span', { class: 'st-bad', html: svg('x') }) : h('span', { class: 'spin sm' });
        return h('div', { class: 'step' + (last && s.state === 'running' ? ' cur' : '') }, icon, h('span', {}, name));
      }));
      if (s.state === 'running') { tt.set(t('正在安装到 ') + target + '：' + (s.steps[s.steps.length - 1] || '…')); await new Promise(r => setTimeout(r, 800)); continue; }
      if (s.state === 'done') {
        tt.set(t('已添加 ') + (s.peer && s.peer.name || target), 'ok'); tt.close(3000);
        refreshAll();
        if (dlg.open) dlg.close();
      } else {
        tt.set(t('安装失败：') + s.error, 'bad'); tt.close(6000);
        lastEl.textContent = '';
        cancel.textContent = t('关闭');
        err.replaceChildren(s.error, ' ', h('button', { class: 'linkbtn', type: 'button', onclick: () => { dlg.close(); peerDialog({ addr: target, name: name.value, prefill: true }, { install: true }); } }, t('修改后重试')));
      }
      return;
    }
  }
}

async function removePeer(r) {
  if (!await confirmDialog(t('移除远程电脑'), t('将从列表中移除“{0}”，对方电脑不受影响。', r.name), t('移除'), true)) return;
  try { await api('/api/peers/' + encodeURIComponent(r.id), { method: 'DELETE' }); } catch (e) { toast(e.message, { kind: 'bad' }); }
  for (const v of [...viewers.values()]) if (v.host.id === r.id) v.close();
  refreshAll();
}

function helpDialog() {
  const dlg = dialog({
    title: t('连接安卓设备'),
    body: [h('ol', { class: 'steps' },
      h('li', {}, t('在手机上打开 '), h('b', {}, t('设置 → 开发者选项 → USB 调试')), t('。没有开发者选项时，在“关于手机”里连续点击版本号 7 次。')),
      h('li', {}, t('用数据线连接电脑，在手机弹窗中点击 '), h('b', {}, t('允许')), '。'),
      h('li', {}, t('小米、红米等机型还需开启 '), h('b', {}, t('USB 调试（安全设置）')), t('，否则无法点击和输入。')),
      h('li', {}, t('设备出现在左侧列表后，点击即可投屏。')))],
    actions: [h('button', { class: 'btn primary', type: 'button', onclick: () => dlg.close() }, t('知道了'))],
  });
}

// 无线连接：二维码配对 / 配对码 / IP 地址。设备需与该电脑在同一网络
function wirelessDialog(hst) {
  const peerQ = 'peer=' + encodeURIComponent(hst.id);
  let job = null, polling = false;
  const tabs = [['qr', t('扫码配对')], ['code', t('配对码')], ['ip', t('IP 地址')]];
  const panes = {}, tabBtns = {};
  // 二维码
  const qrBox = h('div', { class: 'qrbox' }, h('div', { class: 'spin sm' }));
  const qrState = h('div', { class: 'qrstate' });
  panes.qr = h('div', { class: 'pane' }, qrBox, qrState,
    h('div', { class: 'hint' }, t('手机打开 开发者选项 → 无线调试 → 使用二维码配对设备，扫描上方二维码。手机需要与「{0}」在同一网络（Android 11+）。', hst.name)));
  // 配对码
  const pAddr = h('input', { class: 'input', placeholder: '192.168.1.31:37099', autocomplete: 'off' });
  const pCode = h('input', { class: 'input', placeholder: '123456', inputmode: 'numeric', autocomplete: 'off' });
  const pConn = h('input', { class: 'input', placeholder: '192.168.1.31:41235', autocomplete: 'off' });
  panes.code = h('div', { class: 'pane' },
    h('div', { class: 'hint' }, t('手机打开 开发者选项 → 无线调试 → 使用配对码配对设备，填写其中的 IP 地址、端口和配对码。')),
    field(t('配对地址'), pAddr), field(t('配对码'), pCode), field(t('连接地址（可选）'), pConn, t('无线调试页面上方显示的 IP 地址和端口；留空会自动查找')));
  // IP
  const iAddr = h('input', { class: 'input', placeholder: '192.168.1.31:5555', autocomplete: 'off' });
  panes.ip = h('div', { class: 'pane' }, field(t('地址'), iAddr, t('已配对设备在无线调试页面显示的地址，或执行过 adb tcpip 的设备（默认端口 5555）')));
  const err = h('div', { class: 'dlg-err' });
  const ok = h('button', { class: 'btn primary', type: 'submit' }, t('连接'));
  const seg = h('div', { class: 'seg' }, tabs.map(([k, label]) => (tabBtns[k] = h('button', { type: 'button', onclick: () => show(k) }, label))));
  const dlg = dialog({
    title: t('无线连接设备'),
    desc: hst.remote ? t('设备将连接到「{0}」', hst.name) : null,
    body: [seg, panes.qr, panes.code, panes.ip, err],
    actions: [h('button', { class: 'btn', type: 'button', onclick: () => dlg.close() }, t('关闭')), ok],
    onsubmit: submit,
  });
  dlg.classList.add('wide');
  dlg.addEventListener('close', () => { polling = false; if (job) api(`/api/adb/qr/${job}?${peerQ}`, { method: 'DELETE' }).catch(() => {}); });
  function show(k) {
    for (const [key] of tabs) { panes[key].hidden = key !== k; tabBtns[key].classList.toggle('on', key === k); }
    ok.hidden = k === 'qr'; ok.dataset.tab = k; err.textContent = '';
    if (k === 'qr' && !job) startQr();
    (k === 'code' ? pAddr : k === 'ip' ? iAddr : ok).focus();
  }
  async function startQr() {
    qrBox.replaceChildren(h('div', { class: 'spin sm' })); qrState.textContent = '';
    try {
      const r = await api('/api/adb/qr?' + peerQ, { method: 'POST', body: '{}' });
      job = r.job;
      qrBox.replaceChildren(h('img', { src: 'data:image/svg+xml;charset=utf-8,' + encodeURIComponent(r.svg || ''), alt: 'QR' }));
      polling = true; poll();
    } catch (e) { qrBox.replaceChildren(); qrState.textContent = e.message; qrState.className = 'qrstate err'; }
  }
  async function poll() {
    while (polling && job) {
      let s; try { s = await api(`/api/adb/qr/${job}?${peerQ}`); } catch { s = null; }
      if (s) {
        qrState.textContent = s.msg; qrState.className = 'qrstate' + (s.state === 'failed' ? ' err' : s.state === 'done' ? ' ok' : '');
        if (s.state === 'done') { toast(s.msg, { kind: 'ok' }); refreshAll(); job = null; setTimeout(() => dlg.open && dlg.close(), 1200); return; }
        if (s.state === 'failed') {
          job = null;
          if (s.need_connect) { needConnect(s.need_connect, s.msg); return; }
          qrState.append(' ', h('button', { class: 'linkbtn', type: 'button', onclick: startQr }, t('重试')));
          return;
        }
      }
      await new Promise(r => setTimeout(r, 1000));
    }
  }
  // 已配对但没找到连接端口：切到「IP 地址」页，预填手机 IP，让用户补上无线调试页面显示的端口
  function needConnect(host, msg) {
    show('ip');
    iAddr.value = host ? host + ':' : '';
    err.textContent = msg;
    iAddr.focus();
    try { iAddr.setSelectionRange(iAddr.value.length, iAddr.value.length); } catch {}
  }
  async function submit() {
    err.textContent = '';
    const tab = ok.dataset.tab;
    const [path, body] = tab === 'code'
      ? ['/api/adb/pair', { addr: pAddr.value, code: pCode.value, connect: pConn.value }]
      : ['/api/adb/connect', { addr: iAddr.value }];
    ok.disabled = true; const label = ok.textContent; ok.textContent = t('正在连接…');
    try {
      const r = await api(path + '?' + peerQ, { method: 'POST', body: JSON.stringify(body) });
      if (r.need_connect) { refreshAll(); needConnect(r.host, r.msg); }
      else { toast(r.msg, { kind: 'ok' }); refreshAll(); dlg.close(); }
    } catch (e) { err.textContent = e.message; }
    ok.disabled = false; ok.textContent = label;
  }
  show('qr');
}

async function wirelessAction(v, path, label) {
  const tt = toast(label, { sticky: true });
  try {
    const r = await api(path + '?peer=' + encodeURIComponent(v.host.id), { method: 'POST', body: JSON.stringify({ serial: v.dev.serial }) });
    tt.set(r.msg, 'ok');
    await refreshHost(v.host); renderSide();
  } catch (e) { tt.set(e.message, 'bad'); }
  tt.close(4500);
}

// 旧版服务可能返回安装路径和 --data 目录。展示和复制时只取文件名和必要的端口。
function mcpStdioForDisplay(info) {
  const spec = info?.mcp_stdio;
  if (!spec?.command) return null;
  const command = spec.command.split(/[\\/]/).pop();
  const args = ['--mcp'];
  if (spec.args?.includes('--port') || spec.args?.includes('--data')) {
    args.push('--port', String(info.port));
  }
  return command ? { command, args } : null;
}

// 只在配置时查询当前工作台进程。客户端持久化可执行文件路径，重启后无需复用旧 PID。
function localMcpPrompt(info, url, spec, lang) {
  const zh = lang === 'zh';
  const lines = [zh
    ? '请在本机为当前客户端配置名为 droidbridge 的 MCP 服务。已有同名配置请更新，避免重复添加。'
    : 'Add or update one local MCP server named droidbridge in this client. Avoid duplicate entries.'];
  if (spec) {
    const endpoint = new URL('/api/info', url).href;
    const lookup = info.os === 'windows'
      ? `PowerShell: $db = Invoke-RestMethod ${endpoint}; $exe = (Get-Process -Id $db.mcp_stdio.pid -ErrorAction Stop).Path`
      : info.os === 'macos' ? 'macOS: exe=$(ps -p "$dbpid" -o comm=)'
      : 'Linux: exe=$(readlink -f "/proc/$dbpid/exe")';
    const args = JSON.stringify(spec.args);
    lines.push('', zh ? '本机优先使用 stdio。' : 'Prefer stdio on this computer.');
    if (info.mcp_stdio.auto_start) lines.push(zh
      ? '桌面版会复用已运行的服务，未运行时会自动启动到托盘，无需打开主窗口。'
      : 'The desktop app reuses the running service or starts in the system tray without opening the main window.');
    lines.push(...(zh ? [
      `1. GET ${endpoint}，确认 app 为 droidbridge。用 mcp_stdio.pid（dbpid）在本机查找正在运行的程序：`,
      lookup,
      `2. 核对进程监听端口 ${info.port}，且文件名为 ${spec.command}。若 PID 缺失或已变更，按该端口查找并核对 DroidBridge 进程。`,
      `3. 将查到的绝对路径作为 command 写入本机配置，args: ${args}。不要保存 PID，也不要在回复中输出路径。`
    ] : [
      `1. GET ${endpoint} and confirm app is droidbridge. Use mcp_stdio.pid (dbpid) to locate the running executable locally:`,
      lookup,
      `2. Verify the process listens on port ${info.port} and the filename is ${spec.command}. If the PID is missing or stale, find and verify the DroidBridge process listening on that port.`,
      `3. Set command to the resolved absolute path in the local config and args to ${args}. Do not save the PID or include the path in your reply.`
    ]));
    if (spec.args.includes('--port') && info.mcp_stdio.auto_start) lines.push(zh
      ? '此实例使用自定义数据目录。请从该进程的启动参数中仅提取 --data 的目录，转为绝对路径并将 --data 和目录追加到本机 args。不要输出进程命令行。'
      : 'This instance uses a custom data directory. Extract only the --data directory from the running process, resolve it to an absolute path and append --data and the path to the local args. Never print the process command line.');
    lines.push('', zh
      ? '仅当客户端不支持 stdio 或无法启动本机进程时，改用 Streamable HTTP，工作台需保持运行。'
      : 'Only if the client cannot use stdio or launch a local process, use Streamable HTTP and keep DroidBridge running.');
  } else {
    lines.push(zh ? '使用 Streamable HTTP，工作台需保持运行。' : 'Use Streamable HTTP and keep DroidBridge running.');
  }
  lines.push('URL: ' + url);
  lines.push('', zh
    ? '加载配置后，通过该 MCP 服务调用 list_devices。调用成功才算接入完成，设备列表可以为空。若无法验证，请说明原因。'
    : 'Load the configuration and call list_devices through this MCP server. Confirm success only if the call succeeds. An empty list is fine. If verification fails, explain why.');
  return lines.join('\n');
}

/** 设置：左侧页签（常规 / 连接 / 插件）；tab 可指定打开哪一页 */
function settingsDialog(tab) {
  let note = null;
  const changed = () => {
    if (viewers.size && note) note.hidden = false;
    for (const v of viewers.values()) if (v.syncQualityBtn) v.syncQualityBtn();
  };
  const row = (label, ...right) => h('div', { class: 'set-r' }, h('span', { class: 'k' }, label), ...right);
  const sw = (key, def, onChange) => {
    const i = h('input', { type: 'checkbox', onchange: () => { pref.set(key, i.checked ? '1' : '0'); if (onChange) onChange(); } });
    i.checked = pref.get(key, def) === '1';
    return h('label', { class: 'switch' }, i, h('i'));
  };
  const sel = (k) => {
    const s = h('select', { class: 'select', 'aria-label': QUALITY[k].label, onchange: () => { pref.set(k, s.value); changed(); } }, QUALITY[k].opts.map(([v, l]) => h('option', { value: v }, l)));
    s.value = q(k);
    return row(QUALITY[k].label, s);
  };
  const req = (text, v) => [text, h('small', {}, v)];
  const lang = h('select', { class: 'select', 'aria-label': 'Language', onchange: () => { localStorage.setItem('db_lang', lang.value); location.reload(); } },
    h('option', { value: 'zh' }, '简体中文'), h('option', { value: 'en' }, 'English'));
  lang.value = LANG;
  const THEMES = [['auto', t('跟随系统')], ['dark', t('深色')], ['light', t('浅色')]];
  const theme = h('select', { class: 'select', 'aria-label': t('外观'), onchange: () => setTheme(theme.value) }, THEMES.map(([v, l]) => h('option', { value: v }, l)));
  const themePref = pref.get('theme', 'auto');
  theme.value = THEMES.some(([v]) => v === themePref) ? themePref : 'auto';

  // 截图和录屏的保存位置：路径过长时保留末尾；本机才能修改或打开
  let mediaDir = '';
  const dirText = h('bdi', {}, '…');
  const dirEl = h('span', { class: 'v path' }, dirText);
  const setDir = (d) => { mediaDir = d || ''; dirText.textContent = mediaDir || '—'; dirEl.title = mediaDir; };
  api('/api/settings').then(r => setDir(r.media_dir)).catch(() => setDir(''));
  const dirTools = isLocalHost() ? [
    ib('folder', t('打开文件夹'), () => api('/api/media/reveal', { method: 'POST', body: '{}' }).catch(e => toast(e.message, { kind: 'bad' }))),
    ib('edit', t('更改保存位置'), async () => {
      const v = await promptDialog(t('更改保存位置'), null, { value: mediaDir, okText: t('保存') });
      if (v === null || !v.trim() || v.trim() === mediaDir) return;
      try {
        await api('/api/settings', { method: 'PUT', body: JSON.stringify({ media_dir: v.trim() }) });
        setDir(v.trim()); toast(t('已保存'), { kind: 'ok' });
      } catch (e) { toast(e.message, { kind: 'bad', ms: 4000 }); }
    }),
  ] : [];
  // 截屏后自动复制到剪贴板：本机走系统剪贴板，远程浏览器需要 HTTPS
  const shotCopy = sw('shotcopy', '0');
  const shotCopyRow = row(t('截屏后复制到剪贴板'), shotCopy);
  if (!canCopyMedia({ kind: 'shot' })) {
    shotCopy.querySelector('input').disabled = true;
    shotCopyRow.title = t('需要 HTTPS，或在本机浏览器里打开');
  }
  // 手机剪贴板同步到电脑时的提示：默认不提示
  const clipNoteRow = row(t('剪贴板同步时提示'), sw('clipnote', '0'));
  // 录屏帧率
  const recFps = h('select', { class: 'select', 'aria-label': t('录屏帧率'), onchange: () => pref.set('rec_fps', recFps.value) }, [['15', '15 fps'], ['30', '30 fps'], ['60', '60 fps']].map(([v, l]) => h('option', { value: v }, l)));
  recFps.value = pref.get('rec_fps', '30');
  if (![...recFps.options].some(o => o.value === recFps.value)) recFps.value = '30';
  // 下载保存位置：浏览器下载目录 / 每次选择位置 / 这台电脑上的文件夹（仅本机）
  const dlSel = h('select', { class: 'select', 'aria-label': t('下载保存位置'), onchange: () => setDlMode(dlSel.value) },
    [['browser', t('浏览器下载目录')], ['ask', t('每次选择位置')], ...(isLocalHost() ? [['folder', t('保存到文件夹')]] : [])].map(([v, l]) => h('option', { value: v }, l)));
  const dlDirEl = h('span', { class: 'v path' }, '');
  const dlEdit = ib('edit', t('更改文件夹'), async () => {
    const dir = await pickFolderDialog(t('下载保存位置'), pref.get('dl_dir', ''));
    if (dir) { pref.set('dl_dir', dir); dlDirUpdate(); }
  });
  const dlDirUpdate = () => {
    const m = dlMode();
    dlSel.value = m;
    dlDirEl.hidden = dlEdit.hidden = m !== 'folder';
    dlDirEl.textContent = pref.get('dl_dir', '');
    dlDirEl.title = dlDirEl.textContent;
  };
  const setDlMode = async (v) => {
    if (v === 'folder' && !pref.get('dl_dir', '')) {
      const dir = await pickFolderDialog(t('下载保存位置'), '');
      if (!dir) { dlDirUpdate(); return; }
      pref.set('dl_dir', dir);
    }
    pref.set('dl_mode', v);
    dlDirUpdate();
  };
  dlDirUpdate();

  const ips = INFO ? (INFO.ips || []).map(ip => `${ip}:${INFO.port}`) : [];
  const remotePage = /^https?:$/.test(location.protocol) && !isLocalHost();
  const mcpUrl = remotePage ? `${location.protocol}//${location.host}/mcp` : `http://127.0.0.1:${INFO ? INFO.port : 8730}/mcp`;
  const stdioSpec = remotePage ? null : mcpStdioForDisplay(INFO);
  const quoteArg = (s) => /[\s"']/.test(s) ? `"${s.replace(/"/g, '\\"')}"` : s;
  const stdioCmd = stdioSpec ? [stdioSpec.command, ...stdioSpec.args].map(quoteArg).join(' ') : '';
  const mcpPrompt = (() => {
    if (remotePage) {
      return LANG === 'zh'
        ? `请将远程 DroidBridge 添加为 MCP 服务（名称 droidbridge），用于查看和操控其连接的移动设备：\n- 传输方式：Streamable HTTP\n- URL: ${mcpUrl}\n- 请求头：Authorization: Bearer <访问令牌>（请在 DroidBridge 的「设置 → 连接 → 已授权的电脑和浏览器」中生成令牌并替换）\n\n配置完成后，请调用 list_devices 确认连接正常。`
        : `Please add the remote DroidBridge instance as an MCP server (named "droidbridge") to view and control its connected mobile devices:\n- Transport: Streamable HTTP\n- URL: ${mcpUrl}\n- Header: Authorization: Bearer <token> (create a token in DroidBridge under Settings → Connect → Authorized computers and browsers)\n\nAfter configuring, call list_devices to verify the connection.`;
    }
    return localMcpPrompt(INFO, mcpUrl, stdioSpec, LANG);
  })();
  const group = (title, ...rows) => h('section', { class: 'set-g' }, h('div', { class: 'set-t' }, title), h('div', { class: 'set-c' }, rows));
  note = h('div', { class: 'set-n', hidden: true }, h('span', {}, t('已打开的投屏需重新连接才会生效')),
    h('button', { class: 'linkbtn', type: 'button', onclick: () => { for (const v of viewers.values()) v.reconnect(true); note.hidden = true; } }, t('重新连接')));
  const pages = {
    general: { icon: 'sliders', label: t('常规'), build: () => [
      group(t('画面'), sel('size'), sel('rate'), sel('fps'), row(t('保持屏幕常亮'), sw('awake', '1', changed))),
      group(t('声音'),
        row(req(t('默认转发声音'), 'Android 11+'), sw('audio', '0')),
        row(req(t('同时在手机上播放'), 'Android 13+'), sw('audiodup', '0', changed))),
      group(t('通用'),
        row(LANG === 'zh' ? req('语言', 'Language') : req('Language', '语言'), lang),
        row(LANG === 'zh' ? req('外观', 'Appearance') : req('Appearance', '外观'), theme),
        row(t('截图保存位置'), dirEl, ...dirTools),
        shotCopyRow,
        clipNoteRow,
        row(t('录屏帧率'), recFps),
        row(t('下载保存位置'), dlDirEl, dlEdit, dlSel),
        closePrefRow(row)),
      note,
    ] },
    connect: { icon: 'link', label: t('连接'), build: () => [
      ...(securityGroup(group, row) || []),
      group(t('AI 接入（MCP）'),
        stdioCmd ? row(req(t('stdio 命令'), t('本机首选 · 直接运行需加入 PATH')), h('span', { class: 'v mono mcp-cmd', title: stdioCmd }, stdioCmd), ib('copy', t('复制'), () => copyText(stdioCmd))) : null,
        row(t('HTTP 地址'), h('span', { class: 'v mono', title: mcpUrl }, mcpUrl), ib('copy', t('复制'), () => copyText(mcpUrl))),
        row(req(t('给 AI 的配置指令'), t('发给 AI 助手自动配置')), h('button', { class: 'btn sm', type: 'button', onclick: () => copyText(mcpPrompt) }, t('复制指令'))),
        h('pre', { class: 'mcp-prompt' }, mcpPrompt)),
      group(t('本机'),
        updateSettingRow(),
        row(t('名称'), h('span', { class: 'v' }, INFO ? INFO.name : '—')),
        ...(ips.length ? ips : ['—']).map((a, i) => row(i ? '' : t('地址'), h('span', { class: 'v mono' }, a), a === '—' ? null : ib('copy', t('复制'), () => copyText(a))))),
    ] },
    plugins: { icon: 'puzzle', label: t('插件'), build: () => [pluginSettingsPane()] },
    hotkeys: { icon: 'keyboard', label: t('快捷键'), build: () => [hotkeySettingsPane()] },
  };
  let cur = typeof tab === 'string' && pages[tab] ? tab : pref.get('settab', 'general');
  if (!pages[cur]) cur = 'general';
  const content = h('div', { class: 'set-page' });
  const tabs = h('nav', { class: 'set-tabs', role: 'tablist' });
  const built = {};
  const show = (k) => {
    cur = k; pref.set('settab', k);
    for (const b of tabs.children) { const on = b.dataset.k === k; b.classList.toggle('on', on); b.setAttribute('aria-selected', on ? 'true' : 'false'); }
    // 每页只构建一次，来回切换时保留状态（插件页的实时日志等）
    if (!built[k]) built[k] = h('div', { class: 'set-pg' }, pages[k].build());
    content.replaceChildren(built[k]);
    content.scrollTop = 0;
  };
  for (const [k, pg] of Object.entries(pages)) {
    tabs.append(h('button', { type: 'button', role: 'tab', class: 'set-tab', 'data-k': k, title: pg.label, onclick: () => show(k) },
      h('span', { class: 'ico', html: svg(pg.icon) }), h('span', { class: 't' }, pg.label)));
  }
  const ver = INFO ? h('span', { class: 'set-ver' }, `DroidBridge ${INFO.version} · scrcpy ${INFO.scrcpy}`) : null;
  const dlg = dialog({ title: t('设置'), body: [h('div', { class: 'set-wrap' }, tabs, content)], cls: 'settings', actions: [ver, h('button', { class: 'btn primary', type: 'button', onclick: () => dlg.close() }, t('完成'))] });
  show(cur);
  if (typeof pluginSrcDot === 'function') pluginSrcDot();
  dlg.addEventListener('close', () => { if (typeof pluginSettingsPaneClosed === 'function') pluginSettingsPaneClosed(); });
  if (document.activeElement && dlg.contains(document.activeElement)) document.activeElement.blur();
}

// ---------------- 应用管理 ----------------
function appsDialog(hst, dev) {
  const peer = hst.id, serial = dev.serial;
  let apps = [], kind = 'user', runningOnly = false;
  const loadPinned = () => { try { return new Set(JSON.parse(pref.get('pinned_apps', '[]'))); } catch { return new Set(); } };
  let pinned = loadPinned();
  const togglePin = (pkg) => {
    if (pinned.has(pkg)) pinned.delete(pkg); else pinned.add(pkg);
    pref.set('pinned_apps', JSON.stringify([...pinned]));
    render();
  };
  const search = h('input', { class: 'input', type: 'search', placeholder: t('搜索名称或包名'), spellcheck: 'false', oninput: () => render() });
  const segBtn = (k, label) => h('button', { type: 'button', class: k === kind ? 'on' : '', onclick: e => { kind = k; [...seg.children].forEach(b => b.classList.toggle('on', b === e.currentTarget)); render(); } }, label);
  const seg = h('div', { class: 'seg sm' }, segBtn('user', t('用户应用')), segBtn('system', t('系统应用')));
  // 只看正在运行的应用（不分用户 / 系统应用）
  const runningBtn = ib('play', t('只显示运行中'), () => { runningOnly = !runningOnly; runningBtn.classList.toggle('on', runningOnly); render(); });
  const list = h('div', { class: 'apps-list' });
  const count = h('span', { class: 'apps-n' });
  const call = async (a, action, label) => {
    const tt = toast(label + ' ' + (a.name || a.pkg) + '…', { sticky: true });
    try {
      const r = await api('/api/apps/action?peer=' + encodeURIComponent(peer), { method: 'POST', body: JSON.stringify({ serial, pkg: a.pkg, action }) });
      tt.set(r.msg + ' · ' + (a.name || a.pkg), 'ok'); tt.close(2500);
      if (action === 'uninstall') apps = apps.filter(x => x !== a);
      else a.running = action === 'launch' || (action === 'stop' || action === 'clear' ? false : a.running);
      render();
    } catch (e) { tt.set(e.message, 'bad'); tt.close(7000); }
  };
  const clearAndRelaunch = async (a) => {
    if (!await confirmDialog(t('清除“{0}”的数据并重新启动？', a.name || a.pkg), t('应用的全部数据、账号和设置都会被删除，无法恢复。'), t('清数据并重启'), true)) return;
    const tt = toast(t('正在清除') + ' ' + (a.name || a.pkg) + '…', { sticky: true });
    try {
      await api('/api/apps/action?peer=' + encodeURIComponent(peer), { method: 'POST', body: JSON.stringify({ serial, pkg: a.pkg, action: 'clear' }) });
      const r = await api('/api/apps/action?peer=' + encodeURIComponent(peer), { method: 'POST', body: JSON.stringify({ serial, pkg: a.pkg, action: 'launch' }) });
      a.running = true;
      tt.set((r.msg || t('已启动')) + ' · ' + (a.name || a.pkg), 'ok'); tt.close(2500);
      render();
    } catch (e) { tt.set(e.message, 'bad'); tt.close(7000); }
  };
  const moreItems = (a) => {
    // 插件贡献：远程电脑上的设备也用本机插件的菜单
    const plug = pluginMenuItems(hst, 'app', { serial, package: a.pkg });
    return [
      ...plug,
      ...(plug.length ? ['-'] : []),
      { icon: 'stop', label: t('强制停止'), fn: () => call(a, 'stop', t('正在停止')) },
      { icon: 'refresh', label: t('清数据并重启'), fn: () => clearAndRelaunch(a) },
      { icon: 'eraser', label: t('清除数据…'), fn: async () => { if (await confirmDialog(t('清除“{0}”的数据？', a.name || a.pkg), t('应用的全部数据、账号和设置都会被删除，无法恢复。'), t('清除数据'), true)) call(a, 'clear', t('正在清除')); } },
      a.system ? null : { icon: 'trash', label: t('卸载…'), danger: true, fn: async () => { if (await confirmDialog(t('卸载“{0}”？', a.name || a.pkg), t('应用及其数据会从设备上删除。'), t('卸载'), true)) call(a, 'uninstall', t('正在卸载')); } },
    ].filter(Boolean);
  };
  const more = (btn, a) => menu(btn, moreItems(a));
  function render() {
    const q = search.value.trim().toLowerCase();
    const shown = apps
      .filter(a => (runningOnly ? a.running : (kind === 'system') === a.system) && (!q || a.pkg.toLowerCase().includes(q) || (a.name || '').toLowerCase().includes(q)))
      .sort((a, b) => (pinned.has(b.pkg) - pinned.has(a.pkg)));
    count.textContent = t('{0} 个应用', shown.length);
    if (!shown.length) { list.replaceChildren(h('div', { class: 'apps-empty' }, q || runningOnly ? t('没有匹配的应用') : t('没有应用'))); return; }
    list.replaceChildren(...shown.map(a => {
      const isPin = pinned.has(a.pkg);
      const pin = { icon: 'star', label: isPin ? t('取消置顶') : t('置顶'), fn: () => togglePin(a.pkg) };
      const row = ctxMenu(h('div', { class: 'app' + (isPin ? ' pinned' : '') },
        h('div', { class: 't' }, h('b', {}, h('span', {}, a.name || a.pkg),
          isPin ? h('span', { class: 'pin', html: svg('star') }) : null,
          a.running ? h('span', { class: 'run', title: t('正在运行') }) : null), a.name || a.version ? h('small', {}, [a.name ? a.pkg : null, a.version].filter(Boolean).join(' · ')) : null),
        h('div', { class: 'acts' },
          ib('play', t('启动'), () => call(a, 'launch', t('正在启动'))),
          ib('star', pin.label, pin.fn, isPin ? 'on' : ''),
          ib('more', t('更多'), e => more(e.currentTarget, a))))
      , () => [
        { icon: 'play', label: t('启动'), fn: () => call(a, 'launch', t('正在启动')) },
        pin,
        ...moreItems(a),
        '-',
        { icon: 'folder', label: t('打开数据目录'), fn: () => openAppDir(hst, dev, a.pkg, row) },
        { icon: 'copy', label: t('复制包名'), fn: () => copyText(a.pkg) },
      ]);
      return row;
    }));
  }
  async function load() {
    list.replaceChildren(h('div', { class: 'apps-empty' }, h('span', { class: 'spin' }), t('正在读取应用列表…')));
    count.textContent = '';
    try {
      const r = await api('/api/apps?peer=' + encodeURIComponent(peer), { method: 'POST', body: JSON.stringify({ serial }) });
      const coll = new Intl.Collator(LANG === 'zh' ? 'zh-CN' : 'en');
      apps = r.apps.sort((a, b) => coll.compare(a.name || a.pkg, b.name || b.pkg));
      render();
    } catch (e) {
      list.replaceChildren(h('div', { class: 'apps-empty' }, h('span', {}, e.message), h('button', { class: 'btn', type: 'button', onclick: load }, t('重试'))));
    }
  }
  const dlg = dialog({
    title: t('应用管理') + ' · ' + (dev.model || serial), cls: 'apps',
    body: [h('div', { class: 'apps-bar' }, search, seg, runningBtn, ib('refresh', t('刷新'), load)), list],
    actions: [count, h('button', { class: 'btn', type: 'button', onclick: () => dlg.close() }, t('关闭'))],
  });
  load();
}

// ---------------- 批量安装 ----------------
function batchInstallDialog(initial) {
  let file = initial || null, running = false, done = false;
  const picker = h('input', { type: 'file', accept: '.apk', hidden: true, onchange: () => { if (picker.files[0]) { file = picker.files[0]; showFile(); } picker.value = ''; } });
  const fileBtn = h('button', { class: 'bi-file', type: 'button', onclick: () => !running && picker.click() });
  const showFile = () => {
    fileBtn.replaceChildren(h('span', { html: svg('package') }).firstChild, file
      ? h('span', { class: 't' }, h('b', {}, file.name), '  ' + (file.size < 1048576 ? Math.max(1, Math.round(file.size / 1024)) + ' KB' : (file.size / 1048576).toFixed(1) + ' MB'))
      : h('span', { class: 't' }, t('选择 APK 文件')));
    update();
  };
  const rows = [];
  const groups = [];
  for (const hst of hosts.values()) {
    if (hst.error) continue;
    const ready = (hst.devices || []).filter(d => d.state === 'device');
    if (!ready.length) continue;
    const mine = [];
    for (const d of ready) {
      const cb = h('input', { type: 'checkbox', checked: true, onchange: () => update() });
      const res = h('span', { class: 'r' });
      const row = { hst, d, cb, res };
      mine.push(row); rows.push(row);
    }
    const all = h('button', { class: 'linkbtn', type: 'button', onclick: () => { const on = !mine.every(r => r.cb.checked); mine.forEach(r => r.cb.checked = on); update(); } }, t('全选'));
    groups.push(h('div', {}, h('div', { class: 'bi-h' }, hst.remote ? hst.name : t('本机'), all),
      ...mine.map(r => h('label', { class: 'bi-d' }, r.cb, h('span', { class: 't' }, r.d.model || r.d.serial, r.d.model ? h('small', {}, r.d.serial) : null), r.res))));
  }
  const ok = h('button', { class: 'btn primary', type: 'submit' });
  const retry = h('button', { class: 'btn', type: 'button', hidden: true, onclick: () => start(rows.filter(r => r.failed)) }, t('重试失败的设备'));
  function update() {
    if (done) { ok.textContent = t('完成'); ok.disabled = false; return; }
    const n = rows.filter(r => r.cb.checked).length;
    ok.textContent = running ? t('正在安装…') : n ? t('安装到 {0} 台设备', n) : t('安装');
    ok.disabled = running || !file || !n;
  }
  const setRes = (r, kind, text, icon) => { r.res.className = 'r' + (kind ? ' ' + kind : ''); r.res.replaceChildren(icon || '', text); r.res.title = text; };
  async function installOne(r) {
    r.failed = false;
    setRes(r, '', t('安装中'), h('span', { class: 'spin sm' }));
    const spin = h('span', { class: 'spin sm' });
    // 鸿蒙设备安装得久，后台会报告进行到哪一步
    const stage = r.d.kind === 'harmony' ? await installStage(r.hst.id, r.d.serial, file.name, text => setRes(r, '', text, spin)) : null;
    // 部分手机（OPPO、vivo、小米等）需要在设备上点“安装”确认
    const slow = setTimeout(() => { if (!stage) setRes(r, '', t('等待设备上确认…'), spin); }, 10000);
    try {
      const qs = new URLSearchParams({ serial: r.d.serial, peer: r.hst.id, name: file.name, lang: LANG });
      if (stage) qs.set('job', stage.job);
      const resp = await fetch(withToken('/api/push?' + qs), { method: 'POST', body: file });
      const j = await resp.json().catch(() => ({}));
      if (!resp.ok) throw new Error(j.error || ('HTTP ' + resp.status));
      setRes(r, 'ok', t('已安装'), h('span', { html: svg('check') }).firstChild);
    } catch (e) {
      r.failed = true;
      // 鸿蒙设备安装出错时，原因里已经写了接下来该怎么做
      setRes(r, 'bad', stage || r.d.kind === 'harmony' ? e.message : installError(e.message));
      r.res.title = e.message;
    } finally { clearTimeout(slow); if (stage) stage.stop(); }
  }
  async function start(list) {
    running = true; done = false; retry.hidden = true;
    rows.forEach(r => r.cb.disabled = true);
    update();
    // 同时最多装 4 台
    const queue = [...list];
    await Promise.all(Array.from({ length: Math.min(4, queue.length) }, async () => { while (queue.length) await installOne(queue.shift()); }));
    running = false; done = true;
    const failed = rows.filter(r => r.failed).length;
    retry.hidden = !failed;
    update();
    toast(failed ? t('{0} 台安装失败', failed) : t('已安装到 {0} 台设备', list.length), { kind: failed ? 'bad' : 'ok' });
  }
  const dlg = dialog({
    title: t('批量安装 APK'), cls: 'wide',
    body: [fileBtn, picker, groups.length ? h('div', { class: 'bi-list' }, groups) : h('div', { class: 'empty' }, t('没有可用的设备'))],
    actions: [retry, h('button', { class: 'btn', type: 'button', onclick: () => dlg.close() }, t('关闭')), ok],
    onsubmit: () => { if (done) dlg.close(); else if (!running) start(rows.filter(r => r.cb.checked)); },
  });
  showFile();
  if (document.activeElement === fileBtn) fileBtn.blur();
}
// 把 APK 拖到窗口空白处（不在投屏画面上）：批量安装
document.addEventListener('dragover', e => { if (e.dataTransfer && [...e.dataTransfer.types].includes('Files')) e.preventDefault(); });
document.addEventListener('drop', e => {
  const f = [...((e.dataTransfer && e.dataTransfer.files) || [])].find(x => /\.apk$/i.test(x.name));
  e.preventDefault();
  if (f && !document.querySelector('dialog[open]')) batchInstallDialog(f);
});
