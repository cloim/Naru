import assert from 'node:assert/strict';
import test from 'node:test';
import { cloneForm, initialForm } from '../src/container-form.js';

const inspect = {
  Name: '/db',
  Config: { Image: 'postgres:17', Env: ['PATH=/bin', 'A=1'], Cmd: ['postgres', '-c', 'x=a b'] },
  HostConfig: {
    PortBindings: {
      '5432/tcp': [{ HostIp: '127.0.0.1', HostPort: '5432' }],
      '53/udp': [{ HostIp: '', HostPort: '5353' }],
    },
  },
  // 멈춘 컨테이너는 여기가 비어 있다.
  NetworkSettings: { Ports: {} },
  Mounts: [
    {
      Type: 'volume',
      Name: 'pgdata',
      Source: '/var/lib/docker/volumes/pgdata/_data',
      Destination: '/var/lib/postgresql/data',
      RW: true,
    },
    { Type: 'bind', Source: '/mnt/d/conf', Destination: '/conf', RW: false },
  ],
};

test('멈춘 컨테이너를 편집해도 포트가 사라지지 않는다', () => {
  assert.equal(initialForm(inspect).ports, '127.0.0.1:5432:5432, 0.0.0.0:5353:53/udp');
});

test('임의 포트는 실행 중에 배정된 번호로 채운다', () => {
  const random = {
    HostConfig: { PortBindings: { '80/tcp': [{ HostIp: '', HostPort: '' }] } },
    NetworkSettings: {
      Ports: {
        '80/tcp': [
          { HostIp: '0.0.0.0', HostPort: '32768' },
          { HostIp: '::', HostPort: '32768' },
        ],
      },
    },
  };
  assert.equal(initialForm(random).ports, '0.0.0.0:32768:80');
  random.NetworkSettings.Ports = {};
  // 멈춰 있으면 번호를 알 수 없다. 조용히 빼지 않고 0으로 보여 주어 저장할 때 확인하게 한다.
  assert.equal(initialForm(random).ports, '0.0.0.0:0:80');
});

test('복제는 볼륨 이름과 프로토콜을 지키고 호스트 포트만 옮긴다', () => {
  const clone = cloneForm(inspect);
  assert.equal(clone.name, 'db-clone');
  assert.equal(clone.ports, '127.0.0.1:5433:5432, 0.0.0.0:5354:53/udp');
  assert.equal(clone.mounts, 'pgdata:/var/lib/postgresql/data\n/mnt/d/conf:/conf:ro');
  assert.equal(clone.env, 'A=1');
  assert.deepEqual(JSON.parse(clone.command), ['postgres', '-c', 'x=a b']);
});
