/* Leaves the stack unwinding tables out of the release binary.
 *
 * A release build aborts on a panic, so nothing ever reads them, and a stripped
 * binary has no names to print a backtrace with. The compiler writes them all
 * the same, for the sake of the standard library it was given. The tables of the
 * start-up objects stay: those files refer to their own.
 */
SECTIONS
{
    /DISCARD/ : { *(EXCLUDE_FILE(*crtbegin*.o *crtend*.o) .eh_frame) }
}
INSERT BEFORE .text;
