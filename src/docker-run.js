// docker run 명령어를 읽어 생성 양식의 값으로 바꾸고, 양식의 값을 다시 명령어로 만든다.

// 값을 받지 않는 옵션. 여기에 없는 옵션은 다음 단어를 값으로 받는다.
const FLAGS = new Set(
  (
    '--detach --interactive --tty --rm --init --privileged --read-only --publish-all --no-healthcheck ' +
    '--oom-kill-disable --sig-proxy --disable-content-trust --quiet --help -d -i -t -P -q'
  ).split(' '),
);
// Naru는 항상 터미널 없이 백그라운드로 실행하므로, 빠져도 알릴 필요가 없는 옵션이다.
const IMPLIED = new Set('--detach --interactive --tty --quiet -d -i -t -q'.split(' '));
const FIELDS = {
  '--name': 'name',
  '-p': 'ports',
  '--publish': 'ports',
  '-e': 'env',
  '--env': 'env',
  '-v': 'mounts',
  '--volume': 'mounts',
};

// 셸처럼 단어를 나눈다. 따옴표 안의 공백은 보존하고, 줄 끝의 \, ^, `는 다음 줄로 잇는다.
export function splitCommand(text) {
  const source = (text || '').replace(/[\\^`][ \t]*\r?\n/g, ' ');
  const words = [];
  let word = null,
    quote = '';
  for (let i = 0; i < source.length; i++) {
    const c = source[i];
    if (quote) {
      if (c === quote) quote = '';
      else if (quote === '"' && c === '\\' && /["\\]/.test(source[i + 1] || ''))
        word += source[++i];
      else word += c;
    } else if (c === '"' || c === "'") {
      quote = c;
      word ??= '';
    } else if (/\s/.test(c)) {
      if (word !== null) words.push(word);
      word = null;
    } else word = (word ?? '') + c;
  }
  if (word !== null) words.push(word);
  return words;
}

// 옵션 하나를 [이름, 값]으로 읽는다. -dp 8080:80처럼 짧은 옵션을 붙여 쓴 형태는 여러 개로 나눈다.
function readOptions(word, next) {
  if (word.startsWith('--')) {
    const at = word.indexOf('=');
    if (at > 0) return [[word.slice(0, at), word.slice(at + 1)]];
    return [[word, FLAGS.has(word) ? null : next()]];
  }
  const options = [];
  for (let i = 1; i < word.length; i++) {
    const name = '-' + word[i];
    if (FLAGS.has(name)) options.push([name, null]);
    else {
      const rest = word.slice(i + 1).replace(/^=/, '');
      options.push([name, rest || next()]);
      break;
    }
  }
  return options;
}

export function parseDockerRunCommand(text) {
  const words = splitCommand(text);
  if (!words.length) return null;
  let i = 0;
  for (const expected of ['docker', 'container', 'run']) if (words[i] === expected) i++;

  const found = { name: [], ports: [], env: [], mounts: [] };
  // 양식에 넣지 못한 옵션. 조용히 버리면 원래 명령과 다른 컨테이너가 만들어진다.
  const ignored = [];
  while (i < words.length && /^-./.test(words[i])) {
    for (const [name, value] of readOptions(words[i], () => words[++i])) {
      const field = FIELDS[name];
      if (field && value && (field !== 'env' || value.includes('='))) found[field].push(value);
      else if (!IMPLIED.has(name)) ignored.push(value == null ? name : `${name} ${value}`);
    }
    i++;
  }
  const command = words.slice(i + 1);
  return {
    image: words[i] || '',
    name: found.name.at(-1) || '',
    ports: found.ports.join(', '),
    env: found.env.join('\n'),
    mounts: found.mounts.join('\n'),
    // 공백이 든 인수는 문자열로 이으면 다시 나눌 수 없으므로 배열로 보여 준다.
    command: command.some((w) => !w || /[\s"'\\[]/.test(w))
      ? JSON.stringify(command)
      : command.join(' '),
    ignored,
  };
}

const quote = (word) =>
  /^[\w@%+=:,./\\-]+$/.test(word)
    ? word
    : /["$`]/.test(word)
      ? `'${word.replaceAll("'", `'"'"'`)}'`
      : `"${word}"`;

const lines = (text, separator) =>
  (text || '')
    .split(separator)
    .map((line) => line.trim())
    .filter(Boolean);

export function generateDockerRunCommand({ image, name, ports, env, mounts, command }) {
  let args;
  try {
    args = command?.trim().startsWith('[') ? JSON.parse(command) : splitCommand(command);
  } catch {
    // 배열을 입력하는 중이다.
    args = [];
  }
  return [
    'docker run -d',
    ...(name?.trim() ? [`--name ${quote(name.trim())}`] : []),
    ...lines(ports, ',').map((port) => `-p ${port}`),
    ...lines(env, '\n').map((line) => `-e ${quote(line)}`),
    ...lines(mounts, '\n').map((line) => `-v ${quote(line)}`),
    image?.trim() || '<image>',
    ...args.map((arg) => quote(String(arg))),
  ].join(' ');
}
