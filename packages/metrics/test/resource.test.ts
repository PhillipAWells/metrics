import { describe, expect, it } from 'vitest';

import { CreateResource } from '../src/resource.js';

describe('resource', () => {
	it('names the service and keeps extras', () => {
		const resource = CreateResource({ serviceName: 'a', serviceVersion: '1', attributes: { 'service.name': 'b', team: 'x', token: 't' } });
		expect({ ...resource.attributes }).toEqual({ 'service.name': 'a', 'service.version': '1', team: 'x', token: '[REDACTED]' });
	});

	it('requires a service name', () => {
		expect(() => CreateResource({ serviceName: '' })).toThrow('invalid config');
	});
});
