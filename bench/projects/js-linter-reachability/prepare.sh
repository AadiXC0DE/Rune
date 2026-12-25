# The packages of the tests alone: the project's full list also brings a browser and a web site.
start=$PWD
cd "$DEPS/lock"
npm ci --ignore-scripts --no-audit --no-fund --legacy-peer-deps --cache "$TMPDIR/npm"
mv node_modules "$start/node_modules"
# The project uses itself and two of its own folders as packages.
cd "$start/node_modules"
rm -rf eslint eslint-config-eslint @eslint/js
ln -s .. eslint
ln -s ../packages/eslint-config-eslint eslint-config-eslint
ln -s ../../packages/js @eslint/js
