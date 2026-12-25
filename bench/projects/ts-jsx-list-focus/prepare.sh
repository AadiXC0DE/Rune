# The packages of the tests alone: the project's full list also brings two other JavaScript runtimes.
cd "$DEPS/lock"
npm ci --ignore-scripts --no-audit --no-fund --legacy-peer-deps --cache "$TMPDIR/npm"
mv node_modules "$OLDPWD/node_modules"
# Read by the settings of the tests for one of those runtimes, which are not run here.
stub="$OLDPWD/node_modules/vite-plugin-fastly-js-compute"
mkdir "$stub"
echo '{"name": "vite-plugin-fastly-js-compute", "version": "0.0.0", "type": "module", "main": "index.js"}' > "$stub/package.json"
echo "export default () => ({ name: 'not-installed' })" > "$stub/index.js"
