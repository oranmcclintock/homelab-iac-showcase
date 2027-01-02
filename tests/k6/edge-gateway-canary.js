import http from 'k6/http';
import { check } from 'k6';
import { Counter, Rate } from 'k6/metrics';

const BASE_URL =
  __ENV.BASE_URL ||
  'http://rust-edge-gateway.platform-rust.svc.cluster.local:8080';

const burstRateLimited = new Counter('burst_429_total');
const serverErrors = new Rate('server_5xx_rate');

export const options = {
  scenarios: {
    steady: {
      executor: 'constant-arrival-rate',
      rate: 40,
      timeUnit: '1s',
      duration: '30s',
      preAllocatedVUs: 20,
      maxVUs: 50,
      exec: 'steadyTraffic',
    },
    burst: {
      executor: 'constant-arrival-rate',
      rate: 80,
      timeUnit: '1s',
      duration: '15s',
      startTime: '5s',
      preAllocatedVUs: 30,
      maxVUs: 80,
      exec: 'burstTraffic',
    },
  },
  thresholds: {
    'http_req_duration{scenario:steady}': ['p(99)<50'],
    'checks{scenario:steady}': ['rate>0.99'],
    burst_429_total: ['count>0'],
    server_5xx_rate: ['rate==0'],
  },
};

export function steadyTraffic() {
  const payload = JSON.stringify({
    source: `k6-steady-${__VU}`,
    payload: {
      vu: __VU,
      iter: __ITER,
      ts: Date.now(),
    },
  });

  const res = http.post(`${BASE_URL}/v1/events`, payload, {
    headers: { 'Content-Type': 'application/json' },
  });

  serverErrors.add(res.status >= 500);
  check(res, {
    'steady status is 202': (r) => r.status === 202,
  });
}

export function burstTraffic() {
  const payload = JSON.stringify({
    source: 'k6-burst-single-source',
    payload: {
      vu: __VU,
      iter: __ITER,
      ts: Date.now(),
    },
  });

  const res = http.post(`${BASE_URL}/v1/events`, payload, {
    headers: { 'Content-Type': 'application/json' },
  });

  serverErrors.add(res.status >= 500);
  if (res.status === 429) {
    burstRateLimited.add(1);
  }

  check(res, {
    'burst status is 202 or 429': (r) => r.status === 202 || r.status === 429,
    'burst 429 includes Retry-After': (r) =>
      r.status !== 429 || Boolean(r.headers['Retry-After']),
  });
}
