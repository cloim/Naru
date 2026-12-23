import assert from 'node:assert/strict';
import test from 'node:test';
import { generateDockerRunCommand, parseDockerRunCommand, splitCommand } from '../src/docker-run.js';

test('값을 받는 옵션 뒤의 단어를 이미지로 읽지 않는다', () => {
  const parsed = parseDockerRunCommand(
    'docker run -d --memory 512m --restart=always -p 8080:80 --name web nginx:alpine',
  );
  assert.equal(parsed.image, 'nginx:alpine');
  assert.equal(parsed.name, 'web');
  assert.equal(parsed.ports, '8080:80');
  assert.deepEqual(parsed.ignored, ['--memory 512m', '--restart always']);
});

test('따옴표, 줄 잇기와 붙여 쓴 짧은 옵션을 셸처럼 읽는다', () => {
  const parsed = parseDockerRunCommand(
    `docker run -itdp 80:80 -e "NAME=a b" -eMODE='x y' \\\n  -v "D:\\my data:/data" --rm app sh -c "echo hi there"`,
  );
  assert.equal(parsed.image, 'app');
  assert.equal(parsed.ports, '80:80');
  assert.equal(parsed.env, 'NAME=a b\nMODE=x y');
  assert.equal(parsed.mounts, 'D:\\my data:/data');
  assert.deepEqual(JSON.parse(parsed.command), ['sh', '-c', 'echo hi there']);
  assert.deepEqual(parsed.ignored, ['--rm']);
});

test('값이 없는 -e는 양식에 넣지 않고 알린다', () => {
  assert.deepEqual(parseDockerRunCommand('docker run -e TOKEN app').ignored, ['-e TOKEN']);
  assert.equal(parseDockerRunCommand('  '), null);
  assert.equal(parseDockerRunCommand('docker run -d').image, '');
});

test('만든 명령어를 다시 읽으면 같은 값이 된다', () => {
  const form = {
    image: 'app:1',
    name: 'my-app',
    ports: '127.0.0.1:8080:80, 53:53/udp',
    env: 'A=1\nQUOTED=say "hi" $HOME\nSINGLE=it\'s $1',
    mounts: 'data:/data\nD:\\my data:/d',
    command: '["sh","-c","echo \\"$A\\" b"]',
  };
  const { ignored, ...parsed } = parseDockerRunCommand(generateDockerRunCommand(form));
  assert.deepEqual(ignored, []);
  assert.deepEqual({ ...parsed, command: JSON.parse(parsed.command) }, {
    ...form,
    command: JSON.parse(form.command),
  });
  assert.deepEqual(splitCommand(`a "" 'b c'`), ['a', '', 'b c']);
});
