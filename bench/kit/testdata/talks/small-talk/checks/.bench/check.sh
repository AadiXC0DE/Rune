case "$1" in
  2) [ "$(cat value.txt)" = 2 ] ;;
  3) [ "$(cat note.txt)" = pear ] && [ "$(cat extra.txt)" = apple ] ;;
  4) [ "$(cat value.txt)" = 2 ] && [ "$(cat note.txt)" = pear ] && [ ! -e extra.txt ] ;;
  name) [ "$(cat name.txt)" = ada ] ;;
esac
