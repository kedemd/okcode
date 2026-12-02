<?php
/**
 * A registry of items — sample source for tests/robustness.rs (every construct the PHP walk reads).
 * Größe, naïve, 日本語, emoji 😀: multibyte characters for cuts inside a character.
 */
namespace App\Registry;

use App\Contracts\RegistryAware;
use App\Contracts\{Countable as Count, Models\Item as Model};
use function App\Support\helper, App\Support\other as alias;
use const App\Support\LIMIT;
use \Lead\Slash;

define('REGISTRY_VERSION', '1.0');
const DEFAULT_SIZE = 10, MAX_SIZE = 100;

interface Lookup extends \ArrayAccess, Count
{
    const KEY = 'k';
    public function find(string $name): ?Model;
}

trait Logs
{
    protected array $log = [];
    public function note(string $m): void { $this->log[] = $m; }
}

abstract class Base implements Lookup, \JsonSerializable
{
    use Logs;
    public $items = [], $size = DEFAULT_SIZE;
    private static ?int $count = null;

    public function __construct(private int $limit = MAX_SIZE)
    {
        parent::__construct();
        static::boot();
        self::$count = 0;
    }
}

class Item extends Base implements RegistryAware, \Stringable
{
    /**
     * See {@see \App\Registry\Item::get_tags()} for a description of the return value.
     */
    public function __destruct()
    {
        $this->note('bye');
        $f = strlen(...);
        $g = $this->find(...);
        $o = new Model();
        $p = new \App\Other\Thing(1, 2);
        $q = new $cls;
        $r = \App\Support\helper($o)->name()?->value();
        return array_map('helper', [$o, $p]);
    }

    public function get_tags(): array
    {
        include __DIR__ . '/tags.php';
        require_once dirname(__FILE__) . '/../lib/' . 'more.php';
        $fn = 'helper';
        $fn(1);
        $$name(2);
        return [Item::class, 'get_tags'];
    }

    public function find(string $name): ?Model { return null; }
    public function __toString(): string { return "Item {$this->size} ü"; }
}

enum Suit: string implements \JsonSerializable
{
    case Hearts = '♥';
    case Spades = '♠';
    const Wild = self::Spades;
    public function color(): string { return match ($this) { self::Hearts => 'Red', self::Spades => 'Black' }; }
}

function top(int $x): int
{
    function inner() {}
    $anon = new class(1) extends Base implements Lookup { function find(string $n): ?Model { return null; } };
    return $x > 0 ? top($x - 1) : 0;
}

$registry = new Item();
$registry->get_tags();
Item::boot();
echo helper(LIMIT), alias(REGISTRY_VERSION);
?>
<html><body><?= top(3) ?> — ok</body></html>
