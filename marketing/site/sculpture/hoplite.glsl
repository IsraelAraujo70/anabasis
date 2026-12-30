// The sculpture of the landing page: a hoplite in a Corinthian helmet, written as a signed
// distance field. Nothing here is a scan or a photograph. y is up, the figure faces +z.
// Materials: 1 bronze, 2 horsehair crest, 3 cloak, 4 skin, 5 the dark inside the helmet.

float hash(vec2 p) { return fract(sin(dot(p, vec2(127.1, 311.7))) * 43758.5453); }
float noise(vec2 p) {
  vec2 i = floor(p), f = fract(p);
  f = f * f * (3. - 2. * f);
  return mix(mix(hash(i), hash(i + vec2(1, 0)), f.x), mix(hash(i + vec2(0, 1)), hash(i + vec2(1, 1)), f.x), f.y);
}
float smin(float a, float b, float k) { float h = max(k - abs(a - b), 0.) / k; return min(a, b) - h * h * k * .25; }
float smax(float a, float b, float k) { return -smin(-a, -b, k); }
float ellipsoid(vec3 p, vec3 r) { float a = length(p / r), b = length(p / (r * r)); return a * (a - 1.) / b; }
float capsule(vec3 p, vec3 a, vec3 b, float r) { vec3 q = p - a, d = b - a; return length(q - d * clamp(dot(q, d) / dot(d, d), 0., 1.)) - r; }
float key(float y, float a, float b) { return smoothstep(a, b, y); }

// The helmet as a loft: how far it reaches to the side, to the front and to the back at each height.
vec3 profile(float y) {
  float dome = sqrt(max(0., 1. - pow(max(y - .16, 0.) / 1.02, 2.)));
  float side = mix(mix(.66, .74, key(y, -1., -.35)), .80, key(y, -.45, .2));
  float front = mix(mix(1.06, 1.0, key(y, -1.1, -.4)), .93, key(y, -.4, .25));
  float back = mix(.80, .60, key(y, -1.05, -.62));
  back = mix(back, 1.0, key(y, -.62, .22));
  return vec3(side, front, back) * dome;
}
float loft(vec3 p, float grow) {
  float y = min(p.y, 1.13);
  vec3 r = profile(y) + grow;
  float rz = p.z > 0. ? r.y : r.z;
  // A slight keel down the middle of the face, where the two halves of the bronze meet.
  float keel = p.z > 0. ? .045 * exp(-abs(p.x) * 9.) : 0.;
  vec2 q = vec2(p.x / max(r.x, .02), p.z / max(rz + keel, .02));
  float l = length(q);
  float d = (l - 1.) * min(r.x, rz) * .92;
  // Above the crown the loft ends in a point: from there on, the distance to that point.
  return p.y > y ? length(vec2(max(d, 0.), p.y - y - grow * .5)) + (p.y - y) * .2 : d;
}

// The opening of the face, seen from the front: two almond eyes and the slit under the nose guard.
float opening(vec2 q) {
  float x = abs(q.x);
  vec2 e = vec2(x - .335, q.y - .03);
  e = mat2(.978, .208, -.208, .978) * e;
  float eye = max(length(e - vec2(-.01, -.27)) - .385, length(e - vec2(.0, .25)) - .35);
  float w = mix(.115, .185, smoothstep(-.35, -1.1, q.y));
  float slit = max(x - w, q.y - .0);
  float o = smin(eye, slit, .07);
  float guard = max(x - mix(.052, .1, smoothstep(-.5, .1, q.y)), -(q.y + .47));
  return smax(o, -guard, .03);
}
// The lower edge: long cheek pieces in front, a notch at the jaw, the flare over the nape.
float lowerEdge(float z) {
  float cheek = mix(-.70, -1.17, smoothstep(.12, .82, z));
  return mix(cheek, -.86, smoothstep(-.1, -.62, z)) + .1 * exp(-pow((z + .02) * 5., 2.));
}

vec2 helmet(vec3 p) {
  float o = p.z > 0. ? opening(p.xy) : 1.;
  float outer = loft(p, 0.);
  float rim = smoothstep(.075, .045, o) * smoothstep(-.02, .01, o);
  float edge = p.y - lowerEdge(p.z);
  float hem = smoothstep(.09, .06, edge) * smoothstep(-.02, .01, edge);
  // Brows: a raised arch over each eye that meets at the nose.
  float bx = abs(p.x);
  float arch = p.y - (.27 + .10 * sin(clamp(bx / .62, 0., 1.) * 3.14159) - .10 * exp(-bx * 14.));
  float brow = p.z > 0. ? smoothstep(.055, .0, abs(arch)) * smoothstep(.74, .55, bx) : 0.;
  // A ridge that runs round the skull, over the temples.
  float band = smoothstep(.03, .0, abs(p.y - .50 - .10 * p.z)) ;
  outer -= .030 * max(rim, hem) + .040 * brow + .016 * band;
  float shell = smax(outer, -loft(p, -.075), .02);
  shell = smax(shell, -edge, .02);
  shell = smax(shell, -max(o, -p.z), .02);
  float inside = max(loft(p, -.20), -(p.y + .95));
  return shell < inside ? vec2(shell, 1.) : vec2(inside, 5.);
}

vec2 crest(vec3 p) {
  vec2 c = vec2(p.z + .06, p.y - .16);
  float r = length(c);
  float a = atan(c.x, c.y); // 0 at the top, positive to the front
  float ends = smoothstep(1.02, .72, a) * smoothstep(-2.5, -2.05, a);
  float top = 1.12 + ends * (.44 + .07 * cos(a * 1.3) - .10 * smoothstep(-1.2, -2.6, a));
  float comb = sin(a * 95. + noise(vec2(a * 14., r * 3.)) * 3.2) * .5 + .5;
  float tuft = noise(vec2(a * 34., r * 2.2));
  float half_ = mix(.07, .175, smoothstep(1.05, 1.5, r)) - .020 * comb;
  float d = max(abs(p.x) - half_, max(r - top - .045 * tuft, .90 - r));
  d = max(d, max(a - 1.02, -2.5 - a) * r * .9);
  float holder = max(abs(p.x) - .085, max(r - 1.13, .72 - r));
  holder = max(holder, max(a - 1.06, -2.28 - a) * r);
  return d < holder ? vec2(d * .62, 2.) : vec2(holder * .9, 1.);
}

vec2 body(vec3 p) {
  float neck = capsule(p, vec3(0, -.6, -.10), vec3(0, -1.7, -.20), .43);
  neck = smin(neck, capsule(vec3(abs(p.x), p.yz), vec3(.40, -.75, -.16), vec3(.07, -1.62, .22), .10), .16);
  float chest = ellipsoid(p - vec3(0, -2.72, -.16), vec3(1.62, 1.12, .86));
  chest = smin(chest, length(vec3(abs(p.x) - 1.30, p.y + 2.30, p.z + .18)) - .50, .5);
  float skin = smin(neck, chest, .42);
  // The cloak: pinned on the right shoulder, its folds spread from the pin.
  vec3 pin = vec3(-.86, -1.80, .42);
  vec3 q = p - pin;
  float ang = atan(q.y + .10 * q.z, q.x);
  float far = length(q.xy);
  float wave = sin(ang * 15. + 2.2 * noise(vec2(ang * 3., far * 1.2)) + far * 1.1);
  float fold = (wave * .5 + .5) * smoothstep(.05, .9, far);
  float cloak = smin(chest, neck + .06, .55) - .10 - .105 * fold;
  float collar = p.y + 1.62 + .30 * p.x * smoothstep(-.5, .3, p.z) + .42 * smoothstep(-.1, .8, p.z);
  cloak = smax(cloak, collar, .10) ;
  float clasp = length(q * vec3(1, 1, .8)) - .165;
  vec2 res = skin < cloak ? vec2(skin, 4.) : vec2(cloak * .5, 3.);
  if (clasp < res.x) res = vec2(clasp, 1.);
  return res;
}

vec2 map(vec3 p) {
  // The head is turned a little from the shoulders.
  float t = .24; vec3 h = p; h.xz = mat2(cos(t), -sin(t), sin(t), cos(t)) * h.xz;
  vec2 res = helmet(h);
  vec2 c = crest(h); if (c.x < res.x) res = c;
  vec2 b = body(p); if (b.x < res.x) res = b;
  return res;
}
