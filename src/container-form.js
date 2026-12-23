// 컨테이너의 현재 설정(inspect)을 편집 양식의 값으로 바꾼다.

const hostAddress = (ip) =>
  ['', '::', '0.0.0.0', undefined].includes(ip)
    ? '0.0.0.0'
    : ['::1', '127.0.0.1'].includes(ip)
      ? '127.0.0.1'
      : ip;

// 멈춘 컨테이너는 NetworkSettings.Ports가 비어 있으므로 설정값(PortBindings)에서 읽는다.
// 엔진이 고른 임의 포트는 설정값에 번호가 없어, 실행 중에 배정된 번호를 쓴다.
export function portLines(inspect, shift = 0) {
  const assigned = inspect?.NetworkSettings?.Ports || {};
  const configured = inspect?.HostConfig?.PortBindings || {};
  const source = Object.keys(configured).length ? configured : assigned;
  return [
    ...new Set(
      Object.entries(source).flatMap(([target, bindings]) => {
        const [containerPort, protocol = 'tcp'] = target.split('/');
        const known = (bindings || []).every((b) => Number(b.HostPort));
        return (known ? bindings || [] : assigned[target] || bindings).map(
          ({ HostIp, HostPort }) =>
            `${hostAddress(HostIp)}:${Number(HostPort) ? Number(HostPort) + shift : 0}:${containerPort}${protocol === 'tcp' ? '' : `/${protocol}`}`,
        );
      }),
    ),
  ];
}

export function initialForm(inspect) {
  const config = inspect?.Config || {};
  const host = inspect?.HostConfig || {};
  const mounts = (inspect?.Mounts || [])
    .map((mount) => {
      const source = mount.Type === 'volume' ? mount.Name : mount.Source;
      return `${source}:${mount.Destination}${mount.RW ? '' : ':ro'}`;
    })
    .join('\n');
  const nanoCpus =
    host.NanoCpus ||
    (host.CpuQuota > 0 ? (host.CpuQuota / (host.CpuPeriod || 100000)) * 1_000_000_000 : 0);
  return {
    image: config.Image || '',
    name: inspect?.Name?.replace(/^\//, '') || '',
    ports: portLines(inspect).join(', '),
    env: (config.Env || []).join('\n'),
    mounts,
    command: config.Cmd?.length ? JSON.stringify(config.Cmd) : '',
    restart: host.RestartPolicy?.Name || 'no',
    cpus: nanoCpus > 0 ? String(nanoCpus / 1_000_000_000) : '',
    memoryMiB: host.Memory > 0 ? String(Math.round(host.Memory / 1048576)) : '',
  };
}

// 원본과 함께 실행할 수 있도록 이름과 호스트 포트를 바꾼 복제본의 양식.
export function cloneForm(inspect) {
  const { image, name, env, mounts, command } = initialForm(inspect);
  return {
    image,
    name: `${name}-clone`,
    ports: portLines(inspect, 1).join(', '),
    env: env
      .split('\n')
      .filter((line) => !line.startsWith('PATH='))
      .join('\n'),
    mounts,
    command,
  };
}
